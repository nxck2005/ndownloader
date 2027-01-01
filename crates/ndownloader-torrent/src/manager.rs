//! UI-agnostic `TorrentManager` owning a lazy `libtorrent` session on a
//! dedicated background thread, SQLite persistence (`torrents.sqlite`), shared
//! `SpaceReservations`, magnet previews, safe file deletion, ratio auto-stop,
//! `Missing files` recovery, and bounded clean shutdown.

use crate::paths::{
    DeleteOutcome, SanitizedTorrentFile, delete_created_files, existing_files_at, join_relative,
    normalize_path_key, sanitize_torrent_paths,
};
use crate::store::{
    NewTorrentRecord, StopReason, TorrentId, TorrentRecord, TorrentSettings, TorrentStore,
};
use crate::{
    AddTorrentOptions, AlertKind, DiskIoMode, ParsedMagnetInfo, PeerInfo, SessionConfig,
    TorrentAlert, TorrentError, TorrentSession, TorrentStatus, TrackerInfo, file_priority,
    parse_magnet_uri, parse_torrent_bytes, resume_flags,
};
use ndownloader_core::file::{ReservationKey, SpaceGuard, SpaceReservations};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const ACTIVE_TICK_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_TICK_INTERVAL: Duration = Duration::from_millis(500);
const IDLE_STATUS_UPDATE_INTERVAL: Duration = Duration::from_secs(2);
const DETAILS_REFRESH_INTERVAL: Duration = Duration::from_millis(400);
const ACTIVE_DETAILS_FALLBACK_INTERVAL: Duration = Duration::from_secs(1);
const TIMED_SEED_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_PERIODIC_SAVE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const DEFAULT_COUNTER_SAVE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const V2_RESUME_WRITE_RATIO: u64 = 20;
const NORMAL_QUIT_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(30);
pub const WINDOWS_OS_SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);
const TRACKER_STOP_WAIT: Duration = Duration::from_secs(2);

/// Callback supplied by the host app so torrent deletion never touches paths
/// currently owned by HTTP downloads in `ndownloader-core::store::Store`.
pub type ProtectedPathsFn = Arc<dyn Fn() -> HashSet<PathBuf> + Send + Sync>;

/// High-level torrent state displayed in the UI and filtered in the sidebar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TorrentState {
    FetchingMetadata,
    Checking,
    Queued,
    Downloading,
    Stalled,
    Seeding,
    Paused,
    Completed,
    MissingFiles,
    Errored,
    Deleting,
}

impl TorrentState {
    pub fn label(self) -> &'static str {
        match self {
            Self::FetchingMetadata => "Fetching metadata",
            Self::Checking => "Checking",
            Self::Queued => "Queued",
            Self::Downloading => "Downloading",
            Self::Stalled => "Stalled",
            Self::Seeding => "Seeding",
            Self::Paused => "Paused",
            Self::Completed => "Completed",
            Self::MissingFiles => "Missing files",
            Self::Errored => "Errored",
            Self::Deleting => "Deleting",
        }
    }
}

/// Shutdown mode controlling save timeouts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownMode {
    /// Normal user quit: 30 s inactivity timeout (resets per saved torrent) + 2 s trackers.
    NormalQuit,
    /// Windows OS shutdown (`WM_QUERYENDSESSION`): fixed ~20 s total deadline.
    OsShutdown,
}

/// Computes the persistent share ratio used identically by both the UI and the
/// seeding stop rule: `all_time_upload / max(all_time_download, total_done)`.
///
/// Guarded against `0` so pre-existing seeded files (`all_time_download == 0`)
/// start at ratio `0.0` rather than `inf` / `NaN`.
pub fn compute_share_ratio(all_time_upload: i64, all_time_download: i64, total_done: i64) -> f64 {
    let up = all_time_upload.max(0) as f64;
    let denom = all_time_download.max(total_done).max(0) as f64;
    if denom <= 0.0 { 0.0 } else { up / denom }
}

/// Identifier for an active in-dialog magnet metadata preview.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PreviewId(pub u64);

/// Pre-add inspection result shown in the Add Torrent dialog.
#[derive(Clone, Debug)]
pub struct TorrentPreview {
    pub name: String,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub total_size: u64,
    pub is_private: bool,
    pub comment: String,
    pub created_by: String,
    pub trackers: Vec<String>,
    pub files: Vec<SanitizedTorrentFile>,
    pub existing_files: Vec<bool>,
    pub is_duplicate: bool,
    /// Raw `.torrent` bytes ready for [`TorrentManager::add_torrent_bytes`].
    pub torrent_bytes: Vec<u8>,
}

/// Polling state for an active magnet metadata preview.
#[derive(Clone, Debug)]
pub enum MagnetPreviewState {
    Pending,
    Ready(Box<TorrentPreview>),
    Duplicate,
    Failed(String),
}

/// Parameters for adding a `.torrent` (or post-preview magnet).
#[derive(Clone, Debug)]
pub struct AddTorrentRequest {
    pub torrent_bytes: Vec<u8>,
    pub save_dir: PathBuf,
    pub start_paused: bool,
    /// Optional per-file priorities `(file_index, priority)` (defaults to Normal).
    pub file_priorities: Vec<(i32, u8)>,
    /// Extra trackers preserved from a magnet URI (`&tr=`).
    pub extra_trackers: Vec<String>,
    pub magnet_uri: Option<String>,
    pub max_ratio: Option<f64>,
    pub max_seed_minutes: Option<u32>,
}

impl AddTorrentRequest {
    pub fn new(torrent_bytes: Vec<u8>, save_dir: impl Into<PathBuf>) -> Self {
        Self {
            torrent_bytes,
            save_dir: save_dir.into(),
            start_paused: false,
            file_priorities: Vec::new(),
            extra_trackers: Vec::new(),
            magnet_uri: None,
            max_ratio: None,
            max_seed_minutes: None,
        }
    }
}

/// Parameters for adding a magnet URI before metadata finishes arriving ("Add now").
#[derive(Clone, Debug)]
pub struct AddMagnetNowRequest {
    pub magnet_uri: String,
    pub save_dir: PathBuf,
    pub start_paused: bool,
    pub max_ratio: Option<f64>,
    pub max_seed_minutes: Option<u32>,
}

impl AddMagnetNowRequest {
    pub fn new(magnet_uri: impl Into<String>, save_dir: impl Into<PathBuf>) -> Self {
        Self {
            magnet_uri: magnet_uri.into(),
            save_dir: save_dir.into(),
            start_paused: false,
            max_ratio: None,
            max_seed_minutes: None,
        }
    }
}

/// Cached row snapshot served off the UI thread.
#[derive(Clone, Debug)]
pub struct TorrentSnapshot {
    pub id: TorrentId,
    pub name: String,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub save_dir: PathBuf,
    pub state: TorrentState,
    pub stop_reason: StopReason,
    pub ignore_seeding_limits: bool,
    pub progress: f32,
    pub total_done: u64,
    pub total_wanted_done: u64,
    pub total_wanted: u64,
    pub all_time_upload: u64,
    pub all_time_download: u64,
    pub share_ratio: f64,
    pub download_rate_bps: u64,
    pub upload_rate_bps: u64,
    pub active_duration_secs: u64,
    pub finished_duration_secs: u64,
    pub seeding_duration_secs: u64,
    pub num_seeds: i32,
    pub num_peers: i32,
    pub list_seeds: i32,
    pub list_peers: i32,
    pub num_pieces: i32,
    pub total_pieces: i32,
    pub is_private: bool,
    pub pex_disabled: bool,
    pub dht_disabled: bool,
    pub lsd_disabled: bool,
    pub has_metadata: bool,
    /// True only once `cache_flushed_alert` has confirmed all finished pieces hit disk.
    pub ready_to_open: bool,
    pub max_ratio: Option<f64>,
    pub max_seed_minutes: Option<u32>,
    pub added_at_ms: i64,
    pub error: Option<String>,
}

/// Detailed file entry for the inspector Files tab.
#[derive(Clone, Debug)]
pub struct TorrentFileSnapshot {
    pub index: i32,
    pub relative_path: String,
    pub size: u64,
    pub done: u64,
    pub priority: u8,
}

/// Cached inspector details for the currently selected torrent.
#[derive(Clone, Debug)]
pub struct TorrentDetails {
    pub id: TorrentId,
    pub comment: String,
    pub created_by: String,
    pub magnet_uri: String,
    pub piece_states: Vec<u8>,
    pub files: Vec<TorrentFileSnapshot>,
    pub trackers: Vec<TrackerInfo>,
    pub peers: Vec<PeerInfo>,
}

/// Notice emitted by background operations (e.g. kept pre-existing files, locked delete errors).
#[derive(Clone, Debug)]
pub struct TorrentNotice {
    pub message: String,
    pub is_error: bool,
}

/// Construction options for [`TorrentManager`].
pub struct TorrentManagerOptions {
    pub store: TorrentStore,
    pub preview_root: PathBuf,
    pub space: SpaceReservations,
    pub protected_paths: Option<ProtectedPathsFn>,
    /// Override `SessionConfig` (used by loopback offline tests).
    pub loopback_mode: bool,
    pub disk_io: DiskIoMode,
    pub periodic_save_interval: Duration,
    pub counter_save_interval: Duration,
    /// Optional delay before tracker announce drain on shutdown (for tests).
    pub tracker_stop_wait: Duration,
}

impl TorrentManagerOptions {
    pub fn new(store: TorrentStore, data_dir: &Path, space: SpaceReservations) -> Self {
        Self {
            store,
            preview_root: data_dir.join("torrents").join("previews"),
            space,
            protected_paths: None,
            loopback_mode: false,
            disk_io: DiskIoMode::Pread,
            periodic_save_interval: DEFAULT_PERIODIC_SAVE_INTERVAL,
            counter_save_interval: DEFAULT_COUNTER_SAVE_INTERVAL,
            tracker_stop_wait: TRACKER_STOP_WAIT,
        }
    }

    pub fn loopback(store: TorrentStore, preview_root: PathBuf, space: SpaceReservations) -> Self {
        Self {
            store,
            preview_root,
            space,
            protected_paths: None,
            loopback_mode: true,
            disk_io: DiskIoMode::Pread,
            periodic_save_interval: DEFAULT_PERIODIC_SAVE_INTERVAL,
            counter_save_interval: DEFAULT_COUNTER_SAVE_INTERVAL,
            tracker_stop_wait: Duration::from_millis(50),
        }
    }
}

#[derive(Default)]
struct SharedSnapshots {
    rows: Vec<TorrentSnapshot>,
    details: Option<TorrentDetails>,
    notices: Vec<TorrentNotice>,
    settings: TorrentSettings,
    session_active: bool,
    listen_port: u16,
}

/// Handle to the background BitTorrent manager thread.
#[derive(Clone)]
pub struct TorrentManager {
    cmd_tx: mpsc::Sender<Command>,
    shared: Arc<Mutex<SharedSnapshots>>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
    next_preview_id: Arc<AtomicU64>,
}

enum Command {
    InspectTorrent {
        bytes: Vec<u8>,
        save_dir: PathBuf,
        reply: mpsc::Sender<Result<TorrentPreview, TorrentError>>,
    },
    StartMagnetPreview {
        magnet_uri: String,
        preview_id: PreviewId,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    PollMagnetPreview {
        preview_id: PreviewId,
        save_dir: PathBuf,
        reply: mpsc::Sender<Result<MagnetPreviewState, TorrentError>>,
    },
    CancelMagnetPreview {
        preview_id: PreviewId,
        reply: mpsc::Sender<()>,
    },
    ConnectPreviewPeer {
        preview_id: PreviewId,
        ip: String,
        port: u16,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    AddTorrent {
        req: Box<AddTorrentRequest>,
        reply: mpsc::Sender<Result<TorrentId, TorrentError>>,
    },
    AddMagnetNow {
        req: AddMagnetNowRequest,
        reply: mpsc::Sender<Result<TorrentId, TorrentError>>,
    },
    ConnectPeer {
        id: TorrentId,
        ip: String,
        port: u16,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    Pause {
        id: TorrentId,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    Resume {
        id: TorrentId,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    PauseAll {
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    ResumeAll {
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    ForceRecheck {
        id: TorrentId,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    ChangeSaveFolder {
        id: TorrentId,
        new_dir: PathBuf,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    Remove {
        id: TorrentId,
        delete_files: bool,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    RetryDelete {
        id: TorrentId,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    SetFilePriorities {
        id: TorrentId,
        priorities: Vec<(i32, u8)>,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    SetSeedingLimits {
        id: TorrentId,
        max_ratio: Option<f64>,
        max_seed_minutes: Option<u32>,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    SetIgnoreSeedingLimits {
        id: TorrentId,
        ignore: bool,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    SetTorrentRateLimits {
        id: TorrentId,
        download_bps: u64,
        upload_bps: u64,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    AddTracker {
        id: TorrentId,
        url: String,
        tier: i32,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    RemoveTracker {
        id: TorrentId,
        url: String,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    UpdateSettings {
        settings: TorrentSettings,
        reply: mpsc::Sender<Result<(), TorrentError>>,
    },
    SelectTorrent {
        id: Option<TorrentId>,
    },
    RefreshNow {
        reply: mpsc::Sender<()>,
    },
    PrepareOsShutdown {
        deadline: Instant,
        reply: mpsc::Sender<()>,
    },
    RecoverCanceledOsShutdown {
        reply: mpsc::Sender<()>,
    },
    Shutdown {
        mode: ShutdownMode,
        os_deadline: Instant,
        reply: mpsc::Sender<()>,
    },
}

impl TorrentManager {
    /// Creates a new `TorrentManager` and starts its background loop.
    ///
    /// If there are 0 saved non-deleting torrents in `torrents.sqlite`, the
    /// underlying `libtorrent::session` is NOT started until the first add or
    /// magnet preview.
    pub fn new(opts: TorrentManagerOptions) -> Result<Self, TorrentError> {
        let settings = opts.store.load_settings()?;
        let initial_warning = opts.store.take_settings_warning();

        let shared = Arc::new(Mutex::new(SharedSnapshots {
            settings: settings.clone(),
            ..SharedSnapshots::default()
        }));
        if let Some(msg) = initial_warning {
            shared
                .lock()
                .expect("shared mutex poisoned")
                .notices
                .push(TorrentNotice {
                    message: msg,
                    is_error: true,
                });
        }

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::channel();
        let shared_bg = Arc::clone(&shared);

        let handle = thread::Builder::new()
            .name("ndownloader-torrent".into())
            .spawn(move || {
                let mut engine = match WorkerEngine::init(opts, settings, Arc::clone(&shared_bg)) {
                    Ok(eng) => {
                        let _ = init_tx.send(Ok(()));
                        eng
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                engine.run(cmd_rx);
            })
            .map_err(|e| TorrentError::Io(format!("spawn torrent worker: {e}")))?;

        init_rx
            .recv()
            .map_err(|_| TorrentError::Engine("torrent worker exited during startup".into()))??;

        Ok(Self {
            cmd_tx,
            shared,
            worker: Arc::new(Mutex::new(Some(handle))),
            next_preview_id: Arc::new(AtomicU64::new(1)),
        })
    }

    pub fn snapshot(&self) -> Vec<TorrentSnapshot> {
        self.shared
            .lock()
            .expect("shared mutex poisoned")
            .rows
            .clone()
    }

    pub fn selected_details(&self) -> Option<TorrentDetails> {
        self.shared
            .lock()
            .expect("shared mutex poisoned")
            .details
            .clone()
    }

    pub fn take_notices(&self) -> Vec<TorrentNotice> {
        let mut s = self.shared.lock().expect("shared mutex poisoned");
        std::mem::take(&mut s.notices)
    }

    pub fn settings(&self) -> TorrentSettings {
        self.shared
            .lock()
            .expect("shared mutex poisoned")
            .settings
            .clone()
    }

    pub fn is_session_active(&self) -> bool {
        self.shared
            .lock()
            .expect("shared mutex poisoned")
            .session_active
    }

    pub fn listen_port(&self) -> u16 {
        self.shared
            .lock()
            .expect("shared mutex poisoned")
            .listen_port
    }

    pub fn select_torrent(&self, id: Option<TorrentId>) {
        let _ = self.cmd_tx.send(Command::SelectTorrent { id });
    }

    pub fn inspect_torrent_bytes(
        &self,
        bytes: Vec<u8>,
        save_dir: impl Into<PathBuf>,
    ) -> Result<TorrentPreview, TorrentError> {
        self.call(|reply| Command::InspectTorrent {
            bytes,
            save_dir: save_dir.into(),
            reply,
        })
    }

    pub fn start_magnet_preview(
        &self,
        magnet_uri: impl Into<String>,
    ) -> Result<PreviewId, TorrentError> {
        let preview_id = PreviewId(self.next_preview_id.fetch_add(1, Ordering::Relaxed));
        self.call(|reply| Command::StartMagnetPreview {
            magnet_uri: magnet_uri.into(),
            preview_id,
            reply,
        })?;
        Ok(preview_id)
    }

    pub fn poll_magnet_preview(
        &self,
        preview_id: PreviewId,
        save_dir: impl Into<PathBuf>,
    ) -> Result<MagnetPreviewState, TorrentError> {
        self.call(|reply| Command::PollMagnetPreview {
            preview_id,
            save_dir: save_dir.into(),
            reply,
        })
    }

    pub fn cancel_magnet_preview(&self, preview_id: PreviewId) {
        let (tx, rx) = mpsc::channel();
        if self
            .cmd_tx
            .send(Command::CancelMagnetPreview {
                preview_id,
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    pub fn connect_preview_peer(
        &self,
        preview_id: PreviewId,
        ip: impl Into<String>,
        port: u16,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::ConnectPreviewPeer {
            preview_id,
            ip: ip.into(),
            port,
            reply,
        })
    }

    pub fn add_torrent_bytes(&self, req: AddTorrentRequest) -> Result<TorrentId, TorrentError> {
        self.call(|reply| Command::AddTorrent {
            req: Box::new(req),
            reply,
        })
    }

    pub fn add_magnet_now(&self, req: AddMagnetNowRequest) -> Result<TorrentId, TorrentError> {
        self.call(|reply| Command::AddMagnetNow { req, reply })
    }

    pub fn connect_peer(
        &self,
        id: TorrentId,
        ip: impl Into<String>,
        port: u16,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::ConnectPeer {
            id,
            ip: ip.into(),
            port,
            reply,
        })
    }

    pub fn pause(&self, id: TorrentId) -> Result<(), TorrentError> {
        self.call(|reply| Command::Pause { id, reply })
    }

    pub fn resume(&self, id: TorrentId) -> Result<(), TorrentError> {
        self.call(|reply| Command::Resume { id, reply })
    }

    pub fn pause_all(&self) -> Result<(), TorrentError> {
        self.call(|reply| Command::PauseAll { reply })
    }

    pub fn resume_all(&self) -> Result<(), TorrentError> {
        self.call(|reply| Command::ResumeAll { reply })
    }

    pub fn force_recheck(&self, id: TorrentId) -> Result<(), TorrentError> {
        self.call(|reply| Command::ForceRecheck { id, reply })
    }

    pub fn change_save_folder(
        &self,
        id: TorrentId,
        new_dir: impl Into<PathBuf>,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::ChangeSaveFolder {
            id,
            new_dir: new_dir.into(),
            reply,
        })
    }

    pub fn remove(&self, id: TorrentId, delete_files: bool) -> Result<(), TorrentError> {
        self.call(|reply| Command::Remove {
            id,
            delete_files,
            reply,
        })
    }

    pub fn retry_delete(&self, id: TorrentId) -> Result<(), TorrentError> {
        self.call(|reply| Command::RetryDelete { id, reply })
    }

    pub fn set_file_priorities(
        &self,
        id: TorrentId,
        priorities: Vec<(i32, u8)>,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::SetFilePriorities {
            id,
            priorities,
            reply,
        })
    }

    pub fn set_seeding_limits(
        &self,
        id: TorrentId,
        max_ratio: Option<f64>,
        max_seed_minutes: Option<u32>,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::SetSeedingLimits {
            id,
            max_ratio,
            max_seed_minutes,
            reply,
        })
    }

    pub fn set_ignore_seeding_limits(
        &self,
        id: TorrentId,
        ignore: bool,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::SetIgnoreSeedingLimits { id, ignore, reply })
    }

    pub fn set_torrent_rate_limits(
        &self,
        id: TorrentId,
        download_bps: u64,
        upload_bps: u64,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::SetTorrentRateLimits {
            id,
            download_bps,
            upload_bps,
            reply,
        })
    }

    pub fn add_tracker(
        &self,
        id: TorrentId,
        url: impl Into<String>,
        tier: i32,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::AddTracker {
            id,
            url: url.into(),
            tier,
            reply,
        })
    }

    pub fn remove_tracker(
        &self,
        id: TorrentId,
        url: impl Into<String>,
    ) -> Result<(), TorrentError> {
        self.call(|reply| Command::RemoveTracker {
            id,
            url: url.into(),
            reply,
        })
    }

    pub fn update_settings(&self, settings: TorrentSettings) -> Result<(), TorrentError> {
        self.call(|reply| Command::UpdateSettings { settings, reply })
    }

    /// Forces one immediate alert-drain + snapshot refresh cycle (useful in tests).
    pub fn refresh_now(&self) {
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(Command::RefreshNow { reply: tx }).is_ok() {
            let _ = rx.recv();
        }
    }

    /// Reversibly pauses the session and flushes resume data + tracker stop
    /// announces up to `deadline` (for Windows `WM_QUERYENDSESSION`) without
    /// destroying the session or exiting the worker thread.
    ///
    /// If Windows cancels shutdown (`WM_ENDSESSION` with `wParam == 0`), call
    /// [`Self::recover_canceled_os_shutdown`] to resume cleanly.
    pub fn prepare_os_shutdown(&self, deadline: Instant) {
        let (tx, rx) = mpsc::channel();
        if self
            .cmd_tx
            .send(Command::PrepareOsShutdown {
                deadline,
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    /// Resumes the `libtorrent` session after a cancelled Windows OS shutdown.
    pub fn recover_canceled_os_shutdown(&self) {
        let (tx, rx) = mpsc::channel();
        if self
            .cmd_tx
            .send(Command::RecoverCanceledOsShutdown { reply: tx })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    /// Cleanly pauses the session, flushes resume data (download-progress rows
    /// first, always skipping `Missing files`), waits for tracker stop announces,
    /// and joins the background thread.
    pub fn shutdown(&self, mode: ShutdownMode) {
        self.shutdown_with_deadline(mode, Instant::now() + WINDOWS_OS_SHUTDOWN_BUDGET);
    }

    /// Same as [`Self::shutdown`], using a caller-supplied OS shutdown deadline
    /// so HTTP and torrent shutdowns can share one fixed ~20 s budget.
    pub fn shutdown_with_deadline(&self, mode: ShutdownMode, os_deadline: Instant) {
        let (tx, rx) = mpsc::channel();
        if self
            .cmd_tx
            .send(Command::Shutdown {
                mode,
                os_deadline,
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
        if let Some(handle) = self.worker.lock().expect("worker mutex poisoned").take() {
            let _ = handle.join();
        }
    }

    fn call<T>(
        &self,
        build: impl FnOnce(mpsc::Sender<Result<T, TorrentError>>) -> Command,
    ) -> Result<T, TorrentError> {
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(build(tx))
            .map_err(|_| TorrentError::Engine("torrent manager is shut down".into()))?;
        rx.recv()
            .map_err(|_| TorrentError::Engine("torrent worker disconnected".into()))?
    }
}

impl Drop for TorrentManager {
    fn drop(&mut self) {
        // Only shut down when the last `TorrentManager` handle drops.
        if Arc::strong_count(&self.worker) == 1 {
            self.shutdown(ShutdownMode::NormalQuit);
        }
    }
}

// ---------------------------------------------------------------------------
// Background worker state
// ---------------------------------------------------------------------------

struct ManagedTorrent {
    record: TorrentRecord,
    handle_id: Option<i64>,
    /// Isolated temp directory used while an `"Add now"` magnet fetches metadata.
    temp_dir: Option<PathBuf>,
    /// Original magnet trackers extracted from `magnet_uri`.
    magnet_trackers: Vec<String>,
    space_guard: Option<SpaceGuard>,
    last_status: Option<TorrentStatus>,
    comment: String,
    created_by: String,
    is_private: bool,
    /// True while waiting for `TorrentChecked` after initial `stop_when_ready` load.
    awaiting_initial_check: bool,
    /// True while a manually stopped torrent is running a `Force Recheck`.
    paused_recheck_in_progress: bool,
    /// True if we should persist fresh resume data as soon as the next check finishes.
    save_resume_after_check: bool,
    /// True if files disappeared (`fastresume_rejected_alert` or missing on load).
    /// While true, saved `resume_data` MUST NEVER be overwritten!
    missing_files: bool,
    /// True if `resume_data` was unreadable or too large to store.
    corrupt_resume: bool,
    /// True if a disk write/read error (`file_error_alert`) occurred until resumed/rechecked.
    disk_error: bool,
    /// True once `CacheFlushed` arrived (or already seeding on load).
    ready_to_open: bool,
    /// Pending destination directory while `move_storage` is in flight.
    pending_move_dir: Option<PathBuf>,
    /// Last error surfaced for this torrent (move error, corrupt resume, delete error).
    last_error: Option<String>,
    /// Periodic v2/hybrid save throttling bookkeeping.
    last_saved_resume_bytes: u64,
    last_saved_total_done: u64,
    last_saved_at: Instant,
    /// Whether this torrent was previously active (used for stalled classification).
    is_v2_or_hybrid: bool,
}

struct ActivePreview {
    handle_id: i64,
    temp_dir: PathBuf,
    magnet_info: ParsedMagnetInfo,
    ready_bytes: Option<Vec<u8>>,
    error: Option<String>,
}

struct PendingDelete {
    torrent_id: TorrentId,
    infohash_v1: Option<String>,
    infohash_v2: Option<String>,
    /// True when the user asked to delete downloaded files too; false when only
    /// cleaning up libtorrent's hidden `.parts` file ("Remove, keep files").
    delete_disk_files: bool,
}

struct WorkerEngine {
    opts: TorrentManagerOptions,
    settings: TorrentSettings,
    shared: Arc<Mutex<SharedSnapshots>>,
    session: Option<TorrentSession>,
    torrents: HashMap<TorrentId, ManagedTorrent>,
    order: Vec<TorrentId>,
    handle_to_torrent: HashMap<i64, TorrentId>,
    previews: HashMap<PreviewId, ActivePreview>,
    handle_to_preview: HashMap<i64, PreviewId>,
    pending_deletes: HashMap<i64, PendingDelete>,
    /// Number of in-flight `save_resume_data` requests per `libtorrent` handle.
    /// Ensures `save_resume_batch` on shutdown never exits early on a stale earlier
    /// `SaveResumeData` alert (e.g. from a pause right before a file-priority change).
    pending_resume_saves: HashMap<i64, u32>,
    /// Number of in-flight `prioritize_files()` disk round-trips per handle.
    /// `libtorrent` applies file priorities asynchronously on the disk thread and
    /// posts `file_prio_alert` once done; shutdown waits for these before saving
    /// resume data so new priorities are never lost.
    pending_file_prio_updates: HashMap<i64, u32>,
    selected_id: Option<TorrentId>,
    last_published_details_id: Option<TorrentId>,
    snapshots_dirty: bool,
    details_dirty: bool,
    status_update_in_flight: bool,
    os_shutdown_prepared: bool,
    last_update_post: Instant,
    last_details_refresh: Instant,
    last_timed_seed_check: Instant,
    last_periodic_save: Instant,
    last_counter_save: Instant,
    next_temp_seq: u64,
}

impl WorkerEngine {
    fn init(
        opts: TorrentManagerOptions,
        settings: TorrentSettings,
        shared: Arc<Mutex<SharedSnapshots>>,
    ) -> Result<Self, TorrentError> {
        // Clean up any leftover temp preview dirs from an earlier crash.
        let _ = fs::remove_dir_all(&opts.preview_root);

        let now = Instant::now();
        let mut engine = Self {
            opts,
            settings,
            shared,
            session: None,
            torrents: HashMap::new(),
            order: Vec::new(),
            handle_to_torrent: HashMap::new(),
            previews: HashMap::new(),
            handle_to_preview: HashMap::new(),
            pending_deletes: HashMap::new(),
            pending_resume_saves: HashMap::new(),
            pending_file_prio_updates: HashMap::new(),
            selected_id: None,
            last_published_details_id: None,
            snapshots_dirty: true,
            details_dirty: false,
            status_update_in_flight: false,
            os_shutdown_prepared: false,
            last_update_post: now - IDLE_STATUS_UPDATE_INTERVAL,
            last_details_refresh: now - ACTIVE_DETAILS_FALLBACK_INTERVAL,
            last_timed_seed_check: now,
            last_periodic_save: now,
            last_counter_save: now,
            next_temp_seq: 1,
        };

        engine.restore_from_store()?;
        engine.post_status_updates_if_ready();
        engine.publish_snapshots(true);
        Ok(engine)
    }

    fn restore_from_store(&mut self) -> Result<(), TorrentError> {
        let records = self.opts.store.load_all()?;

        // First recover any `deleting = 1` rows left over from a crash or locked-file failure.
        let mut live_records = Vec::new();
        for rec in records {
            if rec.deleting {
                let protected = self.protected_path_keys(rec.id)?;
                let rels: Vec<String> = rec
                    .sanitized_files
                    .iter()
                    .map(|f| f.relative_path.clone())
                    .collect();
                let outcome = delete_created_files(
                    &rec.save_dir,
                    &rels,
                    &rec.created_files_mask,
                    &protected,
                    rec.partfile_name().as_deref(),
                );
                if outcome.failed_files.is_empty() {
                    self.opts.store.delete_torrent(rec.id)?;
                    if let Some(notice) = outcome.kept_notice() {
                        self.push_notice(notice, false);
                    }
                } else {
                    let msg = format_delete_failures(&outcome);
                    self.push_notice(msg.clone(), true);
                    self.insert_deleting_entry(rec, Some(msg));
                }
            } else {
                live_records.push(rec);
            }
        }

        // Lazy session rule: 0 live torrents -> do NOT start `lt::session`!
        if live_records.is_empty() {
            return Ok(());
        }

        for rec in live_records {
            self.restore_one_live_record(rec)?;
        }
        Ok(())
    }

    fn insert_deleting_entry(&mut self, rec: TorrentRecord, error: Option<String>) {
        let id = rec.id;
        let is_v2 = rec.infohash_v2.is_some();
        self.order.push(id);
        self.torrents.insert(
            id,
            ManagedTorrent {
                record: rec,
                handle_id: None,
                temp_dir: None,
                magnet_trackers: Vec::new(),
                space_guard: None,
                last_status: None,
                comment: String::new(),
                created_by: String::new(),
                is_private: false,
                awaiting_initial_check: false,
                paused_recheck_in_progress: false,
                save_resume_after_check: false,
                missing_files: false,
                corrupt_resume: false,
                disk_error: false,
                ready_to_open: false,
                pending_move_dir: None,
                last_error: error,
                last_saved_resume_bytes: 0,
                last_saved_total_done: 0,
                last_saved_at: Instant::now(),
                is_v2_or_hybrid: is_v2,
            },
        );
    }

    fn restore_one_live_record(&mut self, rec: TorrentRecord) -> Result<(), TorrentError> {
        let id = rec.id;
        let magnet_trackers = rec
            .magnet_uri
            .as_deref()
            .and_then(|uri| parse_magnet_uri(uri).ok())
            .map(|m| m.trackers)
            .unwrap_or_default();

        // Unfinished "Add now" magnet (no `torrent_metadata` row):
        if !rec.has_metadata {
            let mut entry = ManagedTorrent {
                is_v2_or_hybrid: rec.infohash_v2.is_some(),
                record: rec,
                handle_id: None,
                temp_dir: None,
                magnet_trackers,
                space_guard: None,
                last_status: None,
                comment: String::new(),
                created_by: String::new(),
                is_private: false,
                awaiting_initial_check: false,
                paused_recheck_in_progress: false,
                save_resume_after_check: false,
                missing_files: false,
                corrupt_resume: false,
                disk_error: false,
                ready_to_open: false,
                pending_move_dir: None,
                last_error: None,
                last_saved_resume_bytes: 0,
                last_saved_total_done: 0,
                last_saved_at: Instant::now(),
            };
            if !entry.record.stop_reason.is_stopped()
                && let Some(uri) = entry.record.magnet_uri.clone()
            {
                let temp_dir = self.allocate_temp_dir()?;
                let disable_pex = !self.settings.enable_pex;
                let ses = self.ensure_session()?;
                let mut add_opts = AddTorrentOptions::from_magnet(uri, &temp_dir);
                add_opts.upload_mode = true;
                add_opts.disable_pex = disable_pex;
                match ses.add_torrent(&add_opts) {
                    Ok(hid) => {
                        entry.handle_id = Some(hid);
                        entry.temp_dir = Some(temp_dir);
                        self.handle_to_torrent.insert(hid, id);
                    }
                    Err(err) => {
                        let _ = fs::remove_dir_all(&temp_dir);
                        entry.last_error = Some(err.to_string());
                    }
                }
            }
            self.order.push(id);
            self.torrents.insert(id, entry);
            return Ok(());
        }

        // Regular torrent with `torrent_metadata` row:
        let meta = self
            .opts
            .store
            .load_metadata(id)?
            .ok_or_else(|| TorrentError::Storage(format!("missing metadata for {id:?}")))?;
        let parsed = parse_torrent_bytes(&meta).ok();
        let resume_blob = self.opts.store.load_resume_data(id)?;
        let resume_len = resume_blob.as_ref().map_or(0, |b| b.len() as u64);
        let is_private = parsed.as_ref().is_some_and(|p| p.is_private);
        let comment = parsed
            .as_ref()
            .map(|p| p.comment.clone())
            .unwrap_or_default();
        let created_by = parsed
            .as_ref()
            .map(|p| p.created_by.clone())
            .unwrap_or_default();
        let is_v2_or_hybrid =
            rec.infohash_v2.is_some() || parsed.as_ref().is_some_and(|p| p.infohash_v2.is_some());

        let renamed: Vec<(i32, String)> = rec
            .sanitized_files
            .iter()
            .map(|f| (f.index, f.relative_path.clone()))
            .collect();
        let disable_pex = !self.settings.enable_pex || is_private;

        let mut add_opts = AddTorrentOptions::from_torrent_bytes(meta.clone(), &rec.save_dir);
        add_opts.renamed_files = renamed.clone();
        add_opts.disable_pex = disable_pex;
        add_opts.stop_when_ready = true;
        add_opts.paused = rec.stop_reason.is_stopped();
        let had_resume = resume_blob.is_some();
        if let Some(blob) = resume_blob {
            add_opts.resume_data = blob;
        } else {
            // Only attach magnet `&tr=` trackers when there is no saved resume_data;
            // once resume_data exists, it is the authoritative tracker list (preserving removals).
            add_opts.extra_trackers = magnet_trackers.clone();
        }

        let ses = self.ensure_session()?;
        let (handle_id, corrupt_resume, last_error) = match ses.add_torrent(&add_opts) {
            Ok(hid) => (Some(hid), false, None),
            Err(err) if had_resume => {
                // Corrupt `resume_data`: NEVER drop the torrent row! Add it paused
                // without resume data and tell the user to run Force Recheck.
                let mut fallback = AddTorrentOptions::from_torrent_bytes(meta, &rec.save_dir);
                fallback.renamed_files = renamed;
                fallback.extra_trackers = magnet_trackers.clone();
                fallback.disable_pex = disable_pex;
                fallback.paused = true;
                match ses.add_torrent(&fallback) {
                    Ok(hid) => (
                        Some(hid),
                        true,
                        Some(format!(
                            "Saved progress could not be read ({err}); run Force Recheck to rebuild"
                        )),
                    ),
                    Err(e2) => (None, true, Some(e2.to_string())),
                }
            }
            Err(err) => (None, false, Some(err.to_string())),
        };

        if let Some(hid) = handle_id {
            self.handle_to_torrent.insert(hid, id);
        }

        let is_stopped = rec.stop_reason.is_stopped();
        self.order.push(id);
        self.torrents.insert(
            id,
            ManagedTorrent {
                record: rec,
                handle_id,
                temp_dir: None,
                magnet_trackers,
                space_guard: None,
                last_status: None,
                comment,
                created_by,
                is_private,
                awaiting_initial_check: handle_id.is_some()
                    && !corrupt_resume
                    && (had_resume || !is_stopped),
                paused_recheck_in_progress: false,
                save_resume_after_check: false,
                missing_files: false,
                corrupt_resume,
                disk_error: false,
                ready_to_open: false,
                pending_move_dir: None,
                last_error,
                last_saved_resume_bytes: resume_len,
                last_saved_total_done: 0,
                last_saved_at: Instant::now(),
                is_v2_or_hybrid,
            },
        );
        Ok(())
    }

    fn ensure_session(&mut self) -> Result<&mut TorrentSession, TorrentError> {
        if self.session.is_none() {
            let cfg = self.build_session_config();
            let ses = TorrentSession::new(&cfg)?;
            let port = ses.listen_port();
            self.session = Some(ses);
            let mut s = self.shared.lock().expect("shared mutex poisoned");
            s.session_active = true;
            s.listen_port = port;
        }
        Ok(self.session.as_mut().expect("session initialized"))
    }

    fn build_session_config(&self) -> SessionConfig {
        if self.opts.loopback_mode {
            let mut cfg = SessionConfig::loopback(self.opts.disk_io);
            cfg.download_rate_limit = self.settings.download_limit_bps.min(i32::MAX as u64) as i32;
            cfg.upload_rate_limit = self.settings.upload_limit_bps.min(i32::MAX as u64) as i32;
            cfg.encryption_mode = self.settings.encryption_mode;
            cfg
        } else {
            let mut cfg = SessionConfig::from_settings(&self.settings);
            cfg.disk_io = self.opts.disk_io;
            cfg
        }
    }

    fn allocate_temp_dir(&mut self) -> Result<PathBuf, TorrentError> {
        let seq = self.next_temp_seq;
        self.next_temp_seq += 1;
        let dir = self.opts.preview_root.join(format!("preview-{seq}"));
        fs::create_dir_all(&dir).map_err(|e| TorrentError::Io(e.to_string()))?;
        Ok(dir)
    }

    fn run(&mut self, cmd_rx: mpsc::Receiver<Command>) {
        loop {
            let wait = if self.has_active_work() {
                ACTIVE_TICK_INTERVAL
            } else {
                IDLE_TICK_INTERVAL
            };
            match cmd_rx.recv_timeout(wait) {
                Ok(cmd) => {
                    if self.handle_command(cmd) {
                        return;
                    }
                    // Drain any queued commands before polling alerts.
                    while let Ok(next) = cmd_rx.try_recv() {
                        if self.handle_command(next) {
                            return;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.perform_shutdown(
                        ShutdownMode::NormalQuit,
                        Instant::now() + WINDOWS_OS_SHUTDOWN_BUDGET,
                    );
                    return;
                }
            }
            self.tick();
        }
    }

    fn has_active_work(&self) -> bool {
        if self.os_shutdown_prepared {
            return false;
        }
        if !self.previews.is_empty()
            || !self.pending_deletes.is_empty()
            || !self.pending_resume_saves.is_empty()
            || !self.pending_file_prio_updates.is_empty()
            || self.status_update_in_flight
        {
            return true;
        }
        self.torrents.values().any(|e| {
            !e.record.deleting
                && (!e.record.stop_reason.is_stopped()
                    || e.awaiting_initial_check
                    || e.paused_recheck_in_progress
                    || e.pending_move_dir.is_some()
                    || (e.record.has_metadata && e.handle_id.is_some() && e.last_status.is_none()))
        })
    }

    fn has_missing_initial_status(&self) -> bool {
        self.torrents.values().any(|e| {
            !e.record.deleting
                && e.record.has_metadata
                && e.handle_id.is_some()
                && e.last_status.is_none()
        })
    }

    fn post_status_updates_if_ready(&mut self) {
        if self.os_shutdown_prepared || self.status_update_in_flight {
            return;
        }
        if let Some(ses) = self.session.as_ref() {
            ses.post_torrent_updates();
            self.status_update_in_flight = true;
            self.last_update_post = Instant::now();
        }
    }

    /// Returns `true` when the worker thread should exit.
    fn handle_command(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::InspectTorrent {
                bytes,
                save_dir,
                reply,
            } => {
                let _ = reply.send(self.cmd_inspect_torrent(bytes, &save_dir, Vec::new()));
            }
            Command::StartMagnetPreview {
                magnet_uri,
                preview_id,
                reply,
            } => {
                let _ = reply.send(self.cmd_start_magnet_preview(&magnet_uri, preview_id));
            }
            Command::PollMagnetPreview {
                preview_id,
                save_dir,
                reply,
            } => {
                self.drain_alerts();
                let _ = reply.send(self.cmd_poll_magnet_preview(preview_id, &save_dir));
            }
            Command::CancelMagnetPreview { preview_id, reply } => {
                self.cleanup_preview(preview_id);
                let _ = reply.send(());
            }
            Command::ConnectPreviewPeer {
                preview_id,
                ip,
                port,
                reply,
            } => {
                let res = self.cmd_connect_preview_peer(preview_id, &ip, port);
                let _ = reply.send(res);
            }
            Command::AddTorrent { req, reply } => {
                let res = self.cmd_add_torrent(*req);
                self.snapshots_dirty = true;
                self.post_status_updates_if_ready();
                self.publish_snapshots(false);
                let _ = reply.send(res);
            }
            Command::AddMagnetNow { req, reply } => {
                let res = self.cmd_add_magnet_now(req);
                self.snapshots_dirty = true;
                self.post_status_updates_if_ready();
                self.publish_snapshots(false);
                let _ = reply.send(res);
            }
            Command::ConnectPeer {
                id,
                ip,
                port,
                reply,
            } => {
                let res = self.cmd_connect_peer(id, &ip, port);
                let _ = reply.send(res);
            }
            Command::Pause { id, reply } => {
                let res = self.cmd_pause(id);
                self.mark_mutated(Some(id));
                self.post_status_updates_if_ready();
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::Resume { id, reply } => {
                let res = self.cmd_resume(id);
                self.mark_mutated(Some(id));
                self.post_status_updates_if_ready();
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::PauseAll { reply } => {
                let res = self.cmd_pause_all();
                self.mark_mutated(None);
                self.post_status_updates_if_ready();
                self.publish_snapshots(self.selected_id.is_some());
                let _ = reply.send(res);
            }
            Command::ResumeAll { reply } => {
                let res = self.cmd_resume_all();
                self.mark_mutated(None);
                self.post_status_updates_if_ready();
                self.publish_snapshots(self.selected_id.is_some());
                let _ = reply.send(res);
            }
            Command::ForceRecheck { id, reply } => {
                let res = self.cmd_force_recheck(id);
                self.mark_mutated(Some(id));
                self.post_status_updates_if_ready();
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::ChangeSaveFolder { id, new_dir, reply } => {
                let res = self.cmd_change_save_folder(id, new_dir);
                self.mark_mutated(Some(id));
                self.post_status_updates_if_ready();
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::Remove {
                id,
                delete_files,
                reply,
            } => {
                let res = self.cmd_remove(id, delete_files);
                self.mark_mutated(Some(id));
                self.publish_snapshots(true);
                let _ = reply.send(res);
            }
            Command::RetryDelete { id, reply } => {
                let res = self.cmd_retry_delete(id);
                self.mark_mutated(Some(id));
                self.publish_snapshots(true);
                let _ = reply.send(res);
            }
            Command::SetFilePriorities {
                id,
                priorities,
                reply,
            } => {
                let res = self.cmd_set_file_priorities(id, &priorities);
                self.mark_mutated(Some(id));
                self.post_status_updates_if_ready();
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::SetSeedingLimits {
                id,
                max_ratio,
                max_seed_minutes,
                reply,
            } => {
                let res = self.cmd_set_seeding_limits(id, max_ratio, max_seed_minutes);
                self.mark_mutated(Some(id));
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::SetIgnoreSeedingLimits { id, ignore, reply } => {
                let res = self.cmd_set_ignore_seeding_limits(id, ignore);
                self.mark_mutated(Some(id));
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::SetTorrentRateLimits {
                id,
                download_bps,
                upload_bps,
                reply,
            } => {
                let res = self.cmd_set_torrent_rate_limits(id, download_bps, upload_bps);
                let _ = reply.send(res);
            }
            Command::AddTracker {
                id,
                url,
                tier,
                reply,
            } => {
                let res = self.cmd_add_tracker(id, &url, tier);
                self.mark_mutated(Some(id));
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::RemoveTracker { id, url, reply } => {
                let res = self.cmd_remove_tracker(id, &url);
                self.mark_mutated(Some(id));
                self.publish_snapshots(self.selected_id == Some(id));
                let _ = reply.send(res);
            }
            Command::UpdateSettings { settings, reply } => {
                let res = self.cmd_update_settings(settings);
                self.mark_mutated(None);
                self.post_status_updates_if_ready();
                self.publish_snapshots(false);
                let _ = reply.send(res);
            }
            Command::SelectTorrent { id } => {
                if self.selected_id != id {
                    self.selected_id = id;
                    self.details_dirty = true;
                    self.publish_snapshots(true);
                }
            }
            Command::RefreshNow { reply } => {
                self.cmd_refresh_now();
                let _ = reply.send(());
            }
            Command::PrepareOsShutdown { deadline, reply } => {
                self.perform_prepare_os_shutdown(deadline);
                let _ = reply.send(());
            }
            Command::RecoverCanceledOsShutdown { reply } => {
                self.perform_recover_canceled_os_shutdown();
                let _ = reply.send(());
            }
            Command::Shutdown {
                mode,
                os_deadline,
                reply,
            } => {
                self.perform_shutdown(mode, os_deadline);
                let _ = reply.send(());
                return true;
            }
        }
        false
    }

    fn mark_mutated(&mut self, id: Option<TorrentId>) {
        self.snapshots_dirty = true;
        if id.is_none() || self.selected_id == id {
            self.details_dirty = true;
        }
    }

    fn tick(&mut self) {
        self.drain_alerts();
        if !self.os_shutdown_prepared {
            self.maybe_post_status_updates();
            self.check_timed_seeding_limits();
            self.maybe_run_periodic_saves();
        }
        self.publish_snapshots(false);
    }

    fn cmd_refresh_now(&mut self) {
        self.drain_alerts();
        if self.session.is_some() && !self.os_shutdown_prepared {
            self.post_status_updates_if_ready();
            let wait_end = Instant::now() + Duration::from_millis(50);
            while self.status_update_in_flight && Instant::now() < wait_end {
                thread::sleep(Duration::from_millis(2));
                self.drain_alerts();
            }
            self.check_timed_seeding_limits_inner(true);
        }
        self.snapshots_dirty = true;
        self.details_dirty = true;
        self.publish_snapshots(true);
    }

    // -----------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------

    fn cmd_inspect_torrent(
        &self,
        bytes: Vec<u8>,
        save_dir: &Path,
        extra_trackers: Vec<String>,
    ) -> Result<TorrentPreview, TorrentError> {
        let info = parse_torrent_bytes(&bytes)?;
        let files = sanitize_torrent_paths(&info.files);
        let existing_files = existing_files_at(save_dir, &files);
        let is_duplicate = self
            .opts
            .store
            .find_duplicate(
                info.infohash_v1.as_deref(),
                info.infohash_v2.as_deref(),
                None,
            )?
            .is_some();

        let mut trackers = info.trackers;
        for tr in extra_trackers {
            if !trackers.contains(&tr) {
                trackers.push(tr);
            }
        }

        Ok(TorrentPreview {
            name: info.name,
            infohash_v1: info.infohash_v1,
            infohash_v2: info.infohash_v2,
            total_size: info.total_size,
            is_private: info.is_private,
            comment: info.comment,
            created_by: info.created_by,
            trackers,
            files,
            existing_files,
            is_duplicate,
            torrent_bytes: bytes,
        })
    }

    fn cmd_start_magnet_preview(
        &mut self,
        magnet_uri: &str,
        preview_id: PreviewId,
    ) -> Result<(), TorrentError> {
        let mag = parse_magnet_uri(magnet_uri)?;
        if self
            .opts
            .store
            .find_duplicate(mag.infohash_v1.as_deref(), mag.infohash_v2.as_deref(), None)?
            .is_some()
        {
            return Err(TorrentError::Duplicate);
        }

        let temp_dir = self.allocate_temp_dir()?;
        let disable_pex = !self.settings.enable_pex;
        let ses = self.ensure_session()?;
        let mut opts = AddTorrentOptions::from_magnet(magnet_uri, &temp_dir);
        opts.upload_mode = true;
        opts.disable_pex = disable_pex;
        let hid = match ses.add_torrent(&opts) {
            Ok(id) => id,
            Err(err) => {
                let _ = fs::remove_dir_all(&temp_dir);
                return Err(err);
            }
        };

        self.handle_to_preview.insert(hid, preview_id);
        self.previews.insert(
            preview_id,
            ActivePreview {
                handle_id: hid,
                temp_dir,
                magnet_info: mag,
                ready_bytes: None,
                error: None,
            },
        );
        Ok(())
    }

    fn cmd_poll_magnet_preview(
        &mut self,
        preview_id: PreviewId,
        save_dir: &Path,
    ) -> Result<MagnetPreviewState, TorrentError> {
        let Some(prev) = self.previews.get(&preview_id) else {
            return Err(TorrentError::InvalidState("unknown magnet preview".into()));
        };
        if let Some(err) = &prev.error {
            let msg = err.clone();
            self.cleanup_preview(preview_id);
            return Ok(MagnetPreviewState::Failed(msg));
        }
        let Some(bytes) = prev.ready_bytes.clone() else {
            return Ok(MagnetPreviewState::Pending);
        };
        let extra_trackers = prev.magnet_info.trackers.clone();
        self.cleanup_preview(preview_id);

        let preview = self.cmd_inspect_torrent(bytes, save_dir, extra_trackers)?;
        if preview.is_duplicate {
            return Ok(MagnetPreviewState::Duplicate);
        }
        Ok(MagnetPreviewState::Ready(Box::new(preview)))
    }

    fn cleanup_preview(&mut self, preview_id: PreviewId) {
        if let Some(prev) = self.previews.remove(&preview_id) {
            self.handle_to_preview.remove(&prev.handle_id);
            if let Some(ses) = self.session.as_mut() {
                let _ = ses.remove_torrent(prev.handle_id, false);
            }
            let _ = fs::remove_dir_all(&prev.temp_dir);
        }
    }

    fn cmd_connect_preview_peer(
        &self,
        preview_id: PreviewId,
        ip: &str,
        port: u16,
    ) -> Result<(), TorrentError> {
        let prev = self
            .previews
            .get(&preview_id)
            .ok_or_else(|| TorrentError::InvalidState("unknown preview id".into()))?;
        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        ses.connect_peer(prev.handle_id, ip, port)
    }

    fn cmd_add_torrent(&mut self, req: AddTorrentRequest) -> Result<TorrentId, TorrentError> {
        let info = parse_torrent_bytes(&req.torrent_bytes)?;
        if self
            .opts
            .store
            .find_duplicate(
                info.infohash_v1.as_deref(),
                info.infohash_v2.as_deref(),
                None,
            )?
            .is_some()
        {
            return Err(TorrentError::Duplicate);
        }

        fs::create_dir_all(&req.save_dir).map_err(|e| TorrentError::Io(e.to_string()))?;
        let sanitized = sanitize_torrent_paths(&info.files);
        let existing = existing_files_at(&req.save_dir, &sanitized);
        let created_mask: Vec<bool> = existing.iter().map(|&ex| !ex).collect();
        let stop_reason = if req.start_paused {
            StopReason::User
        } else {
            StopReason::None
        };

        let (wanted_files, wanted_bytes) =
            wanted_files_and_bytes(&req.save_dir, &sanitized, &req.file_priorities);

        // Strip any overlapping paths from pending `deleting = 1` rows BEFORE inserting.
        let _ = self
            .opts
            .store
            .strip_paths_from_deleting_rows(&req.save_dir, &sanitized)?;
        // Refresh our in-memory `deleting = 1` cache if any were stripped/deleted.
        self.sync_deleting_rows_from_store()?;

        // Check space before committing when starting unpaused.
        let temp_key_guard = if !req.start_paused {
            Some(
                self.opts
                    .space
                    .check_and_reserve_many(
                        ReservationKey::Torrent(-1),
                        &req.save_dir,
                        &wanted_files,
                        wanted_bytes,
                    )
                    .map_err(map_space_err)?,
            )
        } else {
            None
        };

        let new_rec = NewTorrentRecord {
            infohash_v1: info.infohash_v1.clone(),
            infohash_v2: info.infohash_v2.clone(),
            display_name: info.name.clone(),
            magnet_uri: req.magnet_uri.clone(),
            save_dir: req.save_dir.clone(),
            stop_reason,
            ignore_seeding_limits: false,
            max_ratio: req.max_ratio,
            max_seed_minutes: req.max_seed_minutes,
            sanitized_files: sanitized.clone(),
            created_files_mask: created_mask.clone(),
            torrent_data: Some(req.torrent_bytes.clone()),
        };
        let id = self.opts.store.insert_torrent(&new_rec)?;
        drop(temp_key_guard);

        let space_guard = if !req.start_paused {
            match self.opts.space.check_and_reserve_many(
                ReservationKey::Torrent(id.0),
                &req.save_dir,
                &wanted_files,
                wanted_bytes,
            ) {
                Ok(g) => Some(g),
                Err(err) => {
                    let _ = self.opts.store.delete_torrent(id);
                    return Err(map_space_err(err));
                }
            }
        } else {
            None
        };

        // Wait for any in-flight `libtorrent` delete_partfile for this same infohash
        // so the old handle's async disk cleanup finishes before we re-add.
        self.wait_for_pending_delete_of_hash(
            info.infohash_v1.as_deref(),
            info.infohash_v2.as_deref(),
        );

        let renamed: Vec<(i32, String)> = sanitized
            .iter()
            .map(|f| (f.index, f.relative_path.clone()))
            .collect();
        let disable_pex = !self.settings.enable_pex || info.is_private;
        let mut add_opts = AddTorrentOptions::from_torrent_bytes(req.torrent_bytes, &req.save_dir);
        add_opts.renamed_files = renamed;
        add_opts.file_priorities = req.file_priorities;
        add_opts.extra_trackers = req.extra_trackers.clone();
        add_opts.disable_pex = disable_pex;
        add_opts.paused = req.start_paused;

        let hid = match self.ensure_session()?.add_torrent(&add_opts) {
            Ok(h) => h,
            Err(err) => {
                let _ = self.opts.store.delete_torrent(id);
                return Err(err);
            }
        };

        let record = TorrentRecord {
            id,
            infohash_v1: info.infohash_v1.clone(),
            infohash_v2: info.infohash_v2.clone(),
            display_name: info.name,
            magnet_uri: req.magnet_uri,
            save_dir: req.save_dir,
            stop_reason,
            ignore_seeding_limits: false,
            max_ratio: req.max_ratio,
            max_seed_minutes: req.max_seed_minutes,
            sanitized_files: sanitized,
            created_files_mask: created_mask,
            deleting: false,
            added_at_ms: now_unix_ms(),
            has_metadata: true,
        };

        self.handle_to_torrent.insert(hid, id);
        self.order.push(id);
        self.torrents.insert(
            id,
            ManagedTorrent {
                is_v2_or_hybrid: info.infohash_v2.is_some(),
                record,
                handle_id: Some(hid),
                temp_dir: None,
                magnet_trackers: req.extra_trackers,
                space_guard,
                last_status: None,
                comment: info.comment,
                created_by: info.created_by,
                is_private: info.is_private,
                awaiting_initial_check: false,
                paused_recheck_in_progress: false,
                save_resume_after_check: false,
                missing_files: false,
                corrupt_resume: false,
                disk_error: false,
                ready_to_open: false,
                pending_move_dir: None,
                last_error: None,
                last_saved_resume_bytes: 0,
                last_saved_total_done: 0,
                last_saved_at: Instant::now(),
            },
        );
        // Save initial resume data right away so file selections (skipped files) survive crashes.
        self.request_save_resume_data(hid, 0);
        Ok(id)
    }

    fn cmd_add_magnet_now(&mut self, req: AddMagnetNowRequest) -> Result<TorrentId, TorrentError> {
        let mag = parse_magnet_uri(&req.magnet_uri)?;
        if self
            .opts
            .store
            .find_duplicate(mag.infohash_v1.as_deref(), mag.infohash_v2.as_deref(), None)?
            .is_some()
        {
            return Err(TorrentError::Duplicate);
        }

        let display_name = if !mag.display_name.is_empty() {
            mag.display_name.clone()
        } else if let Some(h) = mag.infohash_v2.as_deref().or(mag.infohash_v1.as_deref()) {
            h.to_string()
        } else {
            "Magnet torrent".into()
        };
        let stop_reason = if req.start_paused {
            StopReason::User
        } else {
            StopReason::None
        };

        let new_rec = NewTorrentRecord {
            infohash_v1: mag.infohash_v1.clone(),
            infohash_v2: mag.infohash_v2.clone(),
            display_name: display_name.clone(),
            magnet_uri: Some(req.magnet_uri.clone()),
            save_dir: req.save_dir.clone(),
            stop_reason,
            ignore_seeding_limits: false,
            max_ratio: req.max_ratio,
            max_seed_minutes: req.max_seed_minutes,
            sanitized_files: Vec::new(),
            created_files_mask: Vec::new(),
            torrent_data: None, // Missing `torrent_metadata` row marks "Add now" magnet.
        };
        let id = self.opts.store.insert_torrent(&new_rec)?;

        let (handle_id, temp_dir) = if !req.start_paused {
            let td = self.allocate_temp_dir()?;
            let disable_pex = !self.settings.enable_pex;
            let ses = self.ensure_session()?;
            let mut opts = AddTorrentOptions::from_magnet(&req.magnet_uri, &td);
            opts.upload_mode = true;
            opts.disable_pex = disable_pex;
            match ses.add_torrent(&opts) {
                Ok(hid) => (Some(hid), Some(td)),
                Err(err) => {
                    let _ = fs::remove_dir_all(&td);
                    let _ = self.opts.store.delete_torrent(id);
                    return Err(err);
                }
            }
        } else {
            (None, None)
        };

        if let Some(hid) = handle_id {
            self.handle_to_torrent.insert(hid, id);
        }

        let record = TorrentRecord {
            id,
            infohash_v1: mag.infohash_v1.clone(),
            infohash_v2: mag.infohash_v2.clone(),
            display_name,
            magnet_uri: Some(req.magnet_uri),
            save_dir: req.save_dir,
            stop_reason,
            ignore_seeding_limits: false,
            max_ratio: req.max_ratio,
            max_seed_minutes: req.max_seed_minutes,
            sanitized_files: Vec::new(),
            created_files_mask: Vec::new(),
            deleting: false,
            added_at_ms: now_unix_ms(),
            has_metadata: false,
        };

        self.order.push(id);
        self.torrents.insert(
            id,
            ManagedTorrent {
                is_v2_or_hybrid: mag.infohash_v2.is_some(),
                record,
                handle_id,
                temp_dir,
                magnet_trackers: mag.trackers,
                space_guard: None,
                last_status: None,
                comment: String::new(),
                created_by: String::new(),
                is_private: false,
                awaiting_initial_check: false,
                paused_recheck_in_progress: false,
                save_resume_after_check: false,
                missing_files: false,
                corrupt_resume: false,
                disk_error: false,
                ready_to_open: false,
                pending_move_dir: None,
                last_error: None,
                last_saved_resume_bytes: 0,
                last_saved_total_done: 0,
                last_saved_at: Instant::now(),
            },
        );
        Ok(id)
    }

    fn cmd_connect_peer(&self, id: TorrentId, ip: &str, port: u16) -> Result<(), TorrentError> {
        let entry = self.torrents.get(&id).ok_or(TorrentError::NotFound(id))?;
        let hid = entry
            .handle_id
            .ok_or_else(|| TorrentError::InvalidState("torrent has no active handle".into()))?;
        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        ses.connect_peer(hid, ip, port)
    }

    fn cmd_pause(&mut self, id: TorrentId) -> Result<(), TorrentError> {
        let Some(entry) = self.torrents.get_mut(&id) else {
            return Err(TorrentError::NotFound(id));
        };
        if entry.record.deleting {
            return Err(TorrentError::InvalidState(
                "torrent is being deleted".into(),
            ));
        }

        // Unfinished "Add now" magnet: remove its temp preview handle so it stops fetching.
        if !entry.record.has_metadata {
            if let Some(hid) = entry.handle_id.take() {
                self.handle_to_torrent.remove(&hid);
                if let Some(ses) = self.session.as_mut() {
                    let _ = ses.remove_torrent(hid, false);
                }
            }
            if let Some(td) = entry.temp_dir.take() {
                let _ = fs::remove_dir_all(&td);
            }
            entry.record.stop_reason = StopReason::User;
            self.opts.store.update_stop_reason(
                id,
                StopReason::User,
                entry.record.ignore_seeding_limits,
            )?;
            return Ok(());
        }

        let hid = entry.handle_id;
        let missing = entry.missing_files;
        entry.record.stop_reason = StopReason::User;
        entry.space_guard = None;
        let ignore_limits = entry.record.ignore_seeding_limits;
        self.opts
            .store
            .update_stop_reason(id, StopReason::User, ignore_limits)?;

        if let Some(hid) = hid {
            if let Some(ses) = self.session.as_ref() {
                ses.pause_torrent(hid)?;
            }
            if !missing {
                self.request_save_resume_data(hid, resume_flags::FLUSH_DISK_CACHE);
            }
        }
        Ok(())
    }

    fn cmd_resume(&mut self, id: TorrentId) -> Result<(), TorrentError> {
        let (has_metadata, is_deleting, missing_files, prev_reason, save_dir, files, magnet_uri) = {
            let entry = self.torrents.get(&id).ok_or(TorrentError::NotFound(id))?;
            (
                entry.record.has_metadata,
                entry.record.deleting,
                entry.missing_files,
                entry.record.stop_reason,
                entry.record.save_dir.clone(),
                entry.record.sanitized_files.clone(),
                entry.record.magnet_uri.clone(),
            )
        };
        if is_deleting {
            return Err(TorrentError::InvalidState(
                "torrent is being deleted".into(),
            ));
        }

        // Unfinished "Add now" magnet: restart isolated temp preview fetch.
        if !has_metadata {
            let uri = magnet_uri
                .ok_or_else(|| TorrentError::InvalidState("missing magnet URI".into()))?;
            let already_active = self.torrents.get(&id).and_then(|e| e.handle_id).is_some();
            if !already_active {
                let td = self.allocate_temp_dir()?;
                let disable_pex = !self.settings.enable_pex;
                let ses = self.ensure_session()?;
                let mut opts = AddTorrentOptions::from_magnet(uri, &td);
                opts.upload_mode = true;
                opts.disable_pex = disable_pex;
                let hid = ses.add_torrent(&opts)?;
                self.handle_to_torrent.insert(hid, id);
                if let Some(entry) = self.torrents.get_mut(&id) {
                    entry.handle_id = Some(hid);
                    entry.temp_dir = Some(td);
                    entry.record.stop_reason = StopReason::None;
                }
            }
            self.opts
                .store
                .update_stop_reason(id, StopReason::None, false)?;
            return Ok(());
        }

        // Resuming a torrent stopped by its seeding limit sets `ignore_seeding_limits = true`
        // ONLY if the current effective limit is still reached (so raising the cap first lets
        // the new limit remain active instead of seeding forever).
        let mut ignore_limits = self
            .torrents
            .get(&id)
            .is_some_and(|e| e.record.ignore_seeding_limits);
        if prev_reason == StopReason::SeedingLimit {
            let still_reached = self.torrents.get(&id).is_some_and(|e| {
                let st = e
                    .handle_id
                    .and_then(|hid| self.session.as_ref().and_then(|s| s.status(hid).ok()))
                    .or_else(|| e.last_status.clone());
                st.as_ref()
                    .is_some_and(|s| seeding_limit_reached(e, s, &self.settings))
            });
            if still_reached {
                ignore_limits = true;
            }
        }

        // Missing files recovery check: refuse to overwrite saved progress if still gone.
        if missing_files {
            if !save_dir.exists() || !any_expected_file_exists(&save_dir, &files) {
                let msg = format!(
                    "Files are still missing in {}. Reconnect the drive or change the save folder.",
                    save_dir.display()
                );
                self.push_notice(msg.clone(), true);
                return Err(TorrentError::MissingFiles(msg));
            }
            let priorities = self.current_file_priorities(id);
            let (wanted_files, wanted_bytes) =
                wanted_files_and_bytes(&save_dir, &files, &priorities);
            let guard = self
                .opts
                .space
                .check_and_reserve_many(
                    ReservationKey::Torrent(id.0),
                    &save_dir,
                    &wanted_files,
                    wanted_bytes,
                )
                .map_err(map_space_err)?;
            self.opts
                .store
                .update_stop_reason(id, StopReason::None, ignore_limits)?;
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.record.stop_reason = StopReason::None;
                entry.record.ignore_seeding_limits = ignore_limits;
                entry.space_guard = Some(guard);
            }
            // Files returned: reload using preserved `resume_data` and start!
            return self.reload_torrent_with_preserved_resume(id, false);
        }

        // Reserve space for wanted files before starting.
        let priorities = self.current_file_priorities(id);
        let (wanted_files, wanted_bytes) = wanted_files_and_bytes(&save_dir, &files, &priorities);
        let guard = self
            .opts
            .space
            .check_and_reserve_many(
                ReservationKey::Torrent(id.0),
                &save_dir,
                &wanted_files,
                wanted_bytes,
            )
            .map_err(map_space_err)?;

        self.opts
            .store
            .update_stop_reason(id, StopReason::None, ignore_limits)?;
        let hid = {
            let entry = self.torrents.get_mut(&id).expect("checked");
            entry.record.stop_reason = StopReason::None;
            entry.record.ignore_seeding_limits = ignore_limits;
            entry.paused_recheck_in_progress = false;
            entry.disk_error = false;
            entry.space_guard = Some(guard);
            entry.last_error = None;
            entry.handle_id
        };

        if let Some(hid) = hid {
            if let Some(ses) = self.session.as_ref() {
                ses.resume_torrent(hid)?;
            }
            self.request_save_resume_data(hid, resume_flags::IF_STATE_CHANGED);
        }
        Ok(())
    }

    fn cmd_pause_all(&mut self) -> Result<(), TorrentError> {
        let ids: Vec<TorrentId> = self
            .order
            .iter()
            .copied()
            .filter(|id| {
                self.torrents
                    .get(id)
                    .is_some_and(|e| !e.record.deleting && e.record.stop_reason == StopReason::None)
            })
            .collect();
        for id in ids {
            let _ = self.cmd_pause(id);
        }
        Ok(())
    }

    fn cmd_resume_all(&mut self) -> Result<(), TorrentError> {
        // Resume ONLY `StopReason::User` rows — NEVER restart `StopReason::SeedingLimit`!
        let ids: Vec<TorrentId> = self
            .order
            .iter()
            .copied()
            .filter(|id| {
                self.torrents.get(id).is_some_and(|e| {
                    !e.record.deleting
                        && !e.missing_files
                        && e.record.stop_reason == StopReason::User
                })
            })
            .collect();
        for id in ids {
            let _ = self.cmd_resume(id);
        }
        Ok(())
    }

    fn cmd_force_recheck(&mut self, id: TorrentId) -> Result<(), TorrentError> {
        let (has_metadata, is_deleting, save_dir, files, stop_reason, handle_id, total_done) = {
            let entry = self.torrents.get(&id).ok_or(TorrentError::NotFound(id))?;
            (
                entry.record.has_metadata,
                entry.record.deleting,
                entry.record.save_dir.clone(),
                entry.record.sanitized_files.clone(),
                entry.record.stop_reason,
                entry.handle_id,
                entry
                    .last_status
                    .as_ref()
                    .map_or(0, |s| s.total_done.max(0) as u64),
            )
        };
        if is_deleting || !has_metadata {
            return Err(TorrentError::InvalidState(
                "cannot recheck a torrent without metadata".into(),
            ));
        }

        let has_saved_progress = total_done > 0 || self.opts.store.load_resume_data(id)?.is_some();
        if has_saved_progress
            && (!save_dir.exists() || !any_expected_file_exists(&save_dir, &files))
        {
            let msg = format!(
                "Cannot Force Recheck: save folder or files are missing in {}. Reconnect the drive or change the save folder first.",
                save_dir.display()
            );
            self.push_notice(msg.clone(), true);
            return Err(TorrentError::MissingFiles(msg));
        }

        let hid = handle_id
            .ok_or_else(|| TorrentError::InvalidState("torrent has no active handle".into()))?;
        let keep_stopped = stop_reason.is_stopped();
        if !keep_stopped {
            let priorities = self.current_file_priorities(id);
            let (wanted_files, wanted_bytes) =
                wanted_files_and_bytes(&save_dir, &files, &priorities);
            let guard = self
                .opts
                .space
                .check_and_reserve_many(
                    ReservationKey::Torrent(id.0),
                    &save_dir,
                    &wanted_files,
                    wanted_bytes,
                )
                .map_err(map_space_err)?;
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.space_guard = Some(guard);
            }
        }
        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        ses.force_recheck(hid, keep_stopped)?;

        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.paused_recheck_in_progress = keep_stopped;
            entry.save_resume_after_check = true;
            entry.missing_files = false;
            entry.corrupt_resume = false;
            entry.disk_error = false;
            entry.ready_to_open = false;
            entry.last_error = None;
        }
        Ok(())
    }

    fn cmd_change_save_folder(
        &mut self,
        id: TorrentId,
        new_dir: PathBuf,
    ) -> Result<(), TorrentError> {
        let (is_deleting, has_metadata, missing_files, move_in_flight, files, handle_id) = {
            let entry = self.torrents.get(&id).ok_or(TorrentError::NotFound(id))?;
            (
                entry.record.deleting,
                entry.record.has_metadata,
                entry.missing_files,
                entry.pending_move_dir.is_some(),
                entry.record.sanitized_files.clone(),
                entry.handle_id,
            )
        };
        if is_deleting {
            return Err(TorrentError::InvalidState(
                "torrent is being deleted".into(),
            ));
        }
        if move_in_flight {
            return Err(TorrentError::InvalidState(
                "torrent save folder move is already in progress".into(),
            ));
        }

        // Unfinished "Add now" magnet: just update `save_dir` in SQLite and memory.
        if !has_metadata {
            fs::create_dir_all(&new_dir).map_err(|e| TorrentError::Io(e.to_string()))?;
            self.opts.store.update_save_dir(id, &new_dir, None)?;
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.record.save_dir = new_dir;
            }
            return Ok(());
        }

        // On a `Missing files` row: refuse folders that do not contain any expected
        // torrent file so saved progress and file priorities are never wiped.
        if missing_files {
            if !new_dir.exists() || !any_expected_file_exists(&new_dir, &files) {
                let msg = format!(
                    "No torrent files were found in {}. Choose the folder containing the files.",
                    new_dir.display()
                );
                self.push_notice(msg.clone(), true);
                return Err(TorrentError::MissingFiles(msg));
            }
            let existing = existing_files_at(&new_dir, &files);
            let new_mask: Vec<bool> = existing.iter().map(|&ex| !ex).collect();
            self.opts
                .store
                .update_save_dir(id, &new_dir, Some(&new_mask))?;
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.record.save_dir = new_dir;
                entry.record.created_files_mask = new_mask;
            }
            return self.reload_torrent_with_preserved_resume(id, true);
        }

        fs::create_dir_all(&new_dir).map_err(|e| TorrentError::Io(e.to_string()))?;

        // Healthy torrent: call `move_storage(new_dir, fail_if_exist)`. SQLite
        // `save_dir` is updated ONLY once `StorageMoved` succeeds!
        let hid = handle_id
            .ok_or_else(|| TorrentError::InvalidState("torrent has no active handle".into()))?;
        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        ses.move_storage(hid, &new_dir)?;
        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.pending_move_dir = Some(new_dir);
            entry.last_error = None;
        }
        Ok(())
    }

    /// Re-adds a `MissingFiles` torrent into `libtorrent` after files returned or
    /// the save folder changed, always preserving its saved `resume_data` (skipped
    /// file priorities and lifetime upload/download counters) and rechecking when requested.
    fn reload_torrent_with_preserved_resume(
        &mut self,
        id: TorrentId,
        recheck_after_load: bool,
    ) -> Result<(), TorrentError> {
        let (save_dir, files, magnet_trackers, is_private, stop_reason, old_hid) = {
            let entry = self.torrents.get(&id).ok_or(TorrentError::NotFound(id))?;
            (
                entry.record.save_dir.clone(),
                entry.record.sanitized_files.clone(),
                entry.magnet_trackers.clone(),
                entry.is_private,
                entry.record.stop_reason,
                entry.handle_id,
            )
        };

        if let Some(hid) = old_hid {
            self.handle_to_torrent.remove(&hid);
            self.pending_resume_saves.remove(&hid);
            self.pending_file_prio_updates.remove(&hid);
            if let Some(ses) = self.session.as_mut() {
                let _ = ses.remove_torrent(hid, false);
            }
        }

        let meta = self
            .opts
            .store
            .load_metadata(id)?
            .ok_or_else(|| TorrentError::Storage(format!("missing metadata for {id:?}")))?;
        let resume_blob = self.opts.store.load_resume_data(id)?;
        let had_resume = resume_blob.is_some();

        let renamed: Vec<(i32, String)> = files
            .iter()
            .map(|f| (f.index, f.relative_path.clone()))
            .collect();
        let disable_pex = !self.settings.enable_pex || is_private;

        let mut add_opts = AddTorrentOptions::from_torrent_bytes(meta, &save_dir);
        add_opts.renamed_files = renamed;
        if !had_resume {
            add_opts.extra_trackers = magnet_trackers;
        }
        add_opts.disable_pex = disable_pex;
        add_opts.paused = stop_reason.is_stopped();
        if let Some(blob) = resume_blob {
            add_opts.resume_data = blob;
        }

        let ses = self.ensure_session()?;
        let new_hid = ses.add_torrent(&add_opts)?;
        if recheck_after_load {
            ses.force_recheck(new_hid, stop_reason.is_stopped())?;
        }

        self.handle_to_torrent.insert(new_hid, id);
        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.handle_id = Some(new_hid);
            entry.missing_files = false;
            entry.disk_error = false;
            entry.awaiting_initial_check = false;
            entry.paused_recheck_in_progress = recheck_after_load && stop_reason.is_stopped();
            entry.save_resume_after_check = recheck_after_load;
            entry.ready_to_open = false;
            entry.last_error = None;
        }
        Ok(())
    }

    fn cmd_remove(&mut self, id: TorrentId, delete_files: bool) -> Result<(), TorrentError> {
        let Some(entry) = self.torrents.get(&id) else {
            return Err(TorrentError::NotFound(id));
        };
        if entry.pending_move_dir.is_some() {
            return Err(TorrentError::InvalidState(
                "cannot remove torrent while moving its save folder; wait for the move to finish"
                    .into(),
            ));
        }
        let handle_id = entry.handle_id;
        let temp_dir = entry.temp_dir.clone();
        let has_metadata = entry.record.has_metadata;
        let infohash_v1 = entry.record.infohash_v1.clone();
        let infohash_v2 = entry.record.infohash_v2.clone();

        if !delete_files || !has_metadata {
            if let Some(hid) = handle_id {
                self.handle_to_torrent.remove(&hid);
                self.pending_resume_saves.remove(&hid);
                self.pending_file_prio_updates.remove(&hid);
                if let Some(ses) = self.session.as_mut() {
                    // For real torrents ("Remove, keep files"), still delete libtorrent's
                    // hidden `.parts` file so it is not left orphaned in `save_dir`.
                    let delete_partfile = has_metadata;
                    let _ = ses.remove_torrent(hid, delete_partfile);
                    if delete_partfile {
                        self.pending_deletes.insert(
                            hid,
                            PendingDelete {
                                torrent_id: id,
                                infohash_v1,
                                infohash_v2,
                                delete_disk_files: false,
                            },
                        );
                    }
                }
            }
            if let Some(td) = temp_dir {
                let _ = fs::remove_dir_all(&td);
            }
            self.opts.store.delete_torrent(id)?;
            self.torrents.remove(&id);
            self.order.retain(|&x| x != id);
            if self.selected_id == Some(id) {
                self.selected_id = None;
            }
            return Ok(());
        }

        // Delete with files:
        // 1. Persist `deleting = 1` in SQLite FIRST so a crash/quit mid-delete recovers cleanly.
        self.opts.store.mark_deleting(id)?;
        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.record.deleting = true;
            entry.space_guard = None;
            entry.last_error = None;
        }

        // 2. If `libtorrent` owns a handle, remove it with `delete_partfile` and wait ONLY
        //    for `torrent_deleted_alert` or `torrent_delete_failed_alert` before touching disk!
        if let Some(hid) = handle_id {
            self.handle_to_torrent.remove(&hid);
            self.pending_resume_saves.remove(&hid);
            self.pending_file_prio_updates.remove(&hid);
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.handle_id = None;
                entry.temp_dir = None;
            }
            if let Some(ses) = self.session.as_mut() {
                ses.remove_torrent(hid, true)?;
                self.pending_deletes.insert(
                    hid,
                    PendingDelete {
                        torrent_id: id,
                        infohash_v1,
                        infohash_v2,
                        delete_disk_files: true,
                    },
                );
                return Ok(());
            }
        }

        // No active handle: finish safe disk deletion immediately.
        self.finish_disk_delete(id, true)?;
        Ok(())
    }

    fn cmd_retry_delete(&mut self, id: TorrentId) -> Result<(), TorrentError> {
        let is_deleting = self
            .torrents
            .get(&id)
            .ok_or(TorrentError::NotFound(id))?
            .record
            .deleting;
        if !is_deleting {
            return Err(TorrentError::InvalidState(
                "torrent is not pending deletion".into(),
            ));
        }
        self.finish_disk_delete(id, true)
    }

    fn finish_disk_delete(
        &mut self,
        id: TorrentId,
        also_remove_partfile: bool,
    ) -> Result<(), TorrentError> {
        let Some(rec) = self.torrents.get(&id).map(|e| e.record.clone()) else {
            return Ok(());
        };
        let protected = self.protected_path_keys(id)?;
        let rels: Vec<String> = rec
            .sanitized_files
            .iter()
            .map(|f| f.relative_path.clone())
            .collect();
        let pf = also_remove_partfile.then(|| rec.partfile_name()).flatten();
        let outcome = delete_created_files(
            &rec.save_dir,
            &rels,
            &rec.created_files_mask,
            &protected,
            pf.as_deref(),
        );
        if outcome.failed_files.is_empty() {
            self.opts.store.delete_torrent(id)?;
            self.torrents.remove(&id);
            self.order.retain(|&x| x != id);
            if self.selected_id == Some(id) {
                self.selected_id = None;
            }
            if let Some(notice) = outcome.kept_notice() {
                self.push_notice(notice, false);
            }
            Ok(())
        } else {
            let msg = format_delete_failures(&outcome);
            self.push_notice(msg.clone(), true);
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.last_error = Some(msg.clone());
            }
            Err(TorrentError::Io(msg))
        }
    }

    fn cmd_set_file_priorities(
        &mut self,
        id: TorrentId,
        priorities: &[(i32, u8)],
    ) -> Result<(), TorrentError> {
        // Drain any prior `CacheFlushed` alerts before mutating file priorities so an
        // earlier flush cannot re-set `ready_to_open` after un-skipping a file.
        self.drain_alerts();
        let (hid, save_dir, files, is_stopped) = {
            let entry = self.torrents.get(&id).ok_or(TorrentError::NotFound(id))?;
            (
                entry.handle_id.ok_or_else(|| {
                    TorrentError::InvalidState("torrent has no active handle".into())
                })?,
                entry.record.save_dir.clone(),
                entry.record.sanitized_files.clone(),
                entry.record.stop_reason.is_stopped(),
            )
        };

        // Re-check space reservation when active.
        if !is_stopped {
            let mut merged: HashMap<i32, u8> =
                self.current_file_priorities(id).into_iter().collect();
            for &(idx, prio) in priorities {
                merged.insert(idx, prio);
            }
            let merged_vec: Vec<(i32, u8)> = merged.into_iter().collect();
            let (wanted_files, wanted_bytes) =
                wanted_files_and_bytes(&save_dir, &files, &merged_vec);
            let guard = self
                .opts
                .space
                .check_and_reserve_many(
                    ReservationKey::Torrent(id.0),
                    &save_dir,
                    &wanted_files,
                    wanted_bytes,
                )
                .map_err(map_space_err)?;
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.space_guard = Some(guard);
            }
        }

        let prev_prios: HashMap<i32, u8> = self.current_file_priorities(id).into_iter().collect();
        let unskipping = priorities.iter().any(|&(idx, p)| {
            p > file_priority::SKIP && prev_prios.get(&idx).copied() == Some(file_priority::SKIP)
        });

        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        let expects_file_prio_alert = !priorities.is_empty()
            && ses
                .status(hid)
                .is_ok_and(|st| st.has_metadata && !st.is_seeding);
        ses.set_file_priorities(hid, priorities)?;
        if expects_file_prio_alert {
            *self.pending_file_prio_updates.entry(hid).or_insert(0) += 1;
        }
        if unskipping && let Some(entry) = self.torrents.get_mut(&id) {
            // `prioritize_files()` completes asynchronously on libtorrent's disk thread,
            // so clear `ready_to_open` immediately rather than reading a stale `is_finished`.
            entry.ready_to_open = false;
        }
        if !expects_file_prio_alert {
            self.request_save_resume_data(hid, resume_flags::IF_CONFIG_CHANGED);
        }
        Ok(())
    }

    fn cmd_set_seeding_limits(
        &mut self,
        id: TorrentId,
        max_ratio: Option<f64>,
        max_seed_minutes: Option<u32>,
    ) -> Result<(), TorrentError> {
        let should_stop = {
            let entry = self
                .torrents
                .get_mut(&id)
                .ok_or(TorrentError::NotFound(id))?;
            // Setting a new limit clears the keep-seeding override so the new limit applies.
            entry.record.max_ratio = max_ratio;
            entry.record.max_seed_minutes = max_seed_minutes;
            entry.record.ignore_seeding_limits = false;
            self.opts
                .store
                .update_seeding_limits(id, max_ratio, max_seed_minutes, false)?;
            entry.handle_id.filter(|_| {
                entry.ready_to_open
                    && entry.record.stop_reason == StopReason::None
                    && !entry.missing_files
                    && entry.last_status.as_ref().is_some_and(|st| {
                        st.is_finished && seeding_limit_reached(entry, st, &self.settings)
                    })
            })
        };
        if let Some(hid) = should_stop {
            self.stop_for_seeding_limit(id, hid);
        }
        Ok(())
    }

    fn cmd_set_ignore_seeding_limits(
        &mut self,
        id: TorrentId,
        ignore: bool,
    ) -> Result<(), TorrentError> {
        let should_stop = {
            let entry = self
                .torrents
                .get_mut(&id)
                .ok_or(TorrentError::NotFound(id))?;
            entry.record.ignore_seeding_limits = ignore;
            self.opts.store.update_seeding_limits(
                id,
                entry.record.max_ratio,
                entry.record.max_seed_minutes,
                ignore,
            )?;
            (!ignore)
                .then(|| {
                    entry.handle_id.filter(|_| {
                        entry.ready_to_open
                            && entry.record.stop_reason == StopReason::None
                            && !entry.missing_files
                            && entry.last_status.as_ref().is_some_and(|st| {
                                st.is_finished && seeding_limit_reached(entry, st, &self.settings)
                            })
                    })
                })
                .flatten()
        };
        if let Some(hid) = should_stop {
            self.stop_for_seeding_limit(id, hid);
        }
        Ok(())
    }

    fn cmd_set_torrent_rate_limits(
        &mut self,
        id: TorrentId,
        download_bps: u64,
        upload_bps: u64,
    ) -> Result<(), TorrentError> {
        let hid = self
            .torrents
            .get(&id)
            .ok_or(TorrentError::NotFound(id))?
            .handle_id
            .ok_or_else(|| TorrentError::InvalidState("torrent has no active handle".into()))?;
        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        ses.set_torrent_rate_limits(
            hid,
            download_bps.min(i32::MAX as u64) as i32,
            upload_bps.min(i32::MAX as u64) as i32,
        )?;
        self.request_save_resume_data(hid, resume_flags::IF_CONFIG_CHANGED);
        Ok(())
    }

    fn cmd_add_tracker(&mut self, id: TorrentId, url: &str, tier: i32) -> Result<(), TorrentError> {
        let hid = self
            .torrents
            .get(&id)
            .ok_or(TorrentError::NotFound(id))?
            .handle_id
            .ok_or_else(|| TorrentError::InvalidState("torrent has no active handle".into()))?;
        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        ses.add_tracker(hid, url, tier)?;
        self.request_save_resume_data(hid, resume_flags::IF_CONFIG_CHANGED);
        Ok(())
    }

    fn cmd_remove_tracker(&mut self, id: TorrentId, url: &str) -> Result<(), TorrentError> {
        let hid = self
            .torrents
            .get(&id)
            .ok_or(TorrentError::NotFound(id))?
            .handle_id
            .ok_or_else(|| TorrentError::InvalidState("torrent has no active handle".into()))?;
        let ses = self
            .session
            .as_ref()
            .ok_or_else(|| TorrentError::InvalidState("session not started".into()))?;
        ses.remove_tracker(hid, url)?;
        self.request_save_resume_data(hid, resume_flags::IF_CONFIG_CHANGED);
        Ok(())
    }

    fn cmd_update_settings(&mut self, settings: TorrentSettings) -> Result<(), TorrentError> {
        let pex_changed = self.settings.enable_pex != settings.enable_pex;
        self.opts.store.save_settings(&settings)?;
        self.settings = settings.clone();
        self.shared.lock().expect("shared mutex poisoned").settings = settings;
        let cfg = self.build_session_config();
        let disable_pex = !self.settings.enable_pex;
        if let Some(ses) = self.session.as_mut() {
            ses.apply_settings(&cfg, disable_pex);
            // Toggling `disable_pex` flag does not always trigger `state_update_alert`
            // in libtorrent, so refresh cached statuses once when PEX changes.
            if pex_changed {
                for entry in self.torrents.values_mut() {
                    if let Some(hid) = entry.handle_id
                        && let Ok(st) = ses.status(hid)
                    {
                        entry.last_status = Some(st);
                    }
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Alert handling
    // -----------------------------------------------------------------------

    fn drain_alerts(&mut self) {
        let (alerts, statuses, has_state_update) = match self.session.as_mut() {
            Some(ses) => ses.pop_alerts_with_updates(),
            None => return,
        };
        if has_state_update {
            self.status_update_in_flight = false;
        }
        // Replay `StateUpdate` slices in their exact chronological position among all
        // other alerts so an earlier status snapshot can never clobber a later
        // `TorrentChecked` or `CacheFlushed` transition.
        let mut slots: Vec<Option<TorrentStatus>> = statuses.into_iter().map(Some).collect();
        for alert in alerts {
            if alert.kind == AlertKind::StateUpdate {
                let start = alert.torrent_id.max(0) as usize;
                let count = alert.error_code.max(0) as usize;
                let end = start.saturating_add(count).min(slots.len());
                let slice: Vec<TorrentStatus> = slots[start..end]
                    .iter_mut()
                    .filter_map(Option::take)
                    .collect();
                if !slice.is_empty() {
                    self.apply_status_updates(slice);
                }
            } else {
                self.handle_alert(alert);
            }
        }
    }

    fn apply_status_updates(&mut self, statuses: Vec<TorrentStatus>) {
        let mut to_stop_seeding: Vec<(TorrentId, i64)> = Vec::new();
        for st in statuses {
            let Some(&id) = self.handle_to_torrent.get(&st.id) else {
                continue;
            };
            let Some(entry) = self.torrents.get_mut(&id) else {
                continue;
            };
            if entry.record.deleting || !entry.record.has_metadata {
                continue;
            }
            if !st.is_finished {
                entry.ready_to_open = false;
            }
            if !self.os_shutdown_prepared
                && st.is_finished
                && entry.ready_to_open
                && entry.record.stop_reason == StopReason::None
                && !entry.record.ignore_seeding_limits
                && !entry.missing_files
                && seeding_limit_reached(entry, &st, &self.settings)
                && let Some(hid) = entry.handle_id
            {
                to_stop_seeding.push((id, hid));
            }
            entry.last_status = Some(st);
            self.snapshots_dirty = true;
            if self.selected_id == Some(id) {
                self.details_dirty = true;
            }
        }
        for (id, hid) in to_stop_seeding {
            self.stop_for_seeding_limit(id, hid);
        }
    }

    fn stop_for_seeding_limit(&mut self, id: TorrentId, hid: i64) {
        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.record.stop_reason = StopReason::SeedingLimit;
            entry.space_guard = None;
        }
        let _ = self
            .opts
            .store
            .update_stop_reason(id, StopReason::SeedingLimit, false);
        if let Some(ses) = self.session.as_ref() {
            let _ = ses.pause_torrent(hid);
        }
        self.request_save_resume_data(hid, resume_flags::FLUSH_DISK_CACHE);
        self.mark_mutated(Some(id));
    }

    fn handle_alert(&mut self, alert: TorrentAlert) {
        // Check active magnet preview handles first.
        if let Some(&preview_id) = self.handle_to_preview.get(&alert.torrent_id) {
            if let Some(prev) = self.previews.get_mut(&preview_id) {
                match alert.kind {
                    AlertKind::MetadataReceived if !alert.payload.is_empty() => {
                        prev.ready_bytes = Some(alert.payload);
                    }
                    AlertKind::TorrentError => {
                        prev.error = Some(alert.message);
                    }
                    _ => {}
                }
            }
            return;
        }

        // Check pending delete handles (`torrent_deleted_alert` / `torrent_delete_failed_alert`).
        if matches!(
            alert.kind,
            AlertKind::TorrentDeleted | AlertKind::TorrentDeleteFailed
        ) && let Some(pending) = self.pending_deletes.remove(&alert.torrent_id)
        {
            if !pending.delete_disk_files {
                // Keep-files removal only waited on libtorrent's partfile cleanup.
                return;
            }
            if alert.kind == AlertKind::TorrentDeleteFailed && alert.error_code != 0 {
                let msg = format!(
                    "Could not remove torrent storage: {} (will retry on next start)",
                    alert.message
                );
                self.push_notice(msg.clone(), true);
                if let Some(entry) = self.torrents.get_mut(&pending.torrent_id) {
                    entry.last_error = Some(msg);
                }
                return;
            }
            // Empty error code on `TorrentDeleteFailed` means no storage existed yet: continue!
            let _ = self.finish_disk_delete(pending.torrent_id, false);
            return;
        }

        let Some(&id) = self.handle_to_torrent.get(&alert.torrent_id) else {
            return;
        };

        self.snapshots_dirty = true;
        if self.selected_id == Some(id) {
            self.details_dirty = true;
        }

        match alert.kind {
            AlertKind::MetadataReceived => {
                self.on_add_now_metadata_received(id, alert.payload);
            }
            AlertKind::SaveResumeData => {
                self.note_resume_alert(alert.torrent_id);
                self.on_save_resume_data(id, &alert.payload);
            }
            AlertKind::SaveResumeDataFailed => {
                self.note_resume_alert(alert.torrent_id);
                // `resume_data_not_modified` is expected for idle periodic saves.
                if !alert.is_not_modified && !alert.message.is_empty() {
                    self.push_notice(
                        format!("Could not save torrent progress: {}", alert.message),
                        true,
                    );
                }
            }
            AlertKind::FastresumeRejected => {
                // Missing file / unplugged drive: enter MissingFiles and NEVER overwrite saved resume_data!
                if let Some(entry) = self.torrents.get_mut(&id) {
                    let expect_missing = alert.is_missing_file
                        || !entry.record.save_dir.exists()
                        || !any_expected_file_exists(
                            &entry.record.save_dir,
                            &entry.record.sanitized_files,
                        );
                    if expect_missing {
                        entry.missing_files = true;
                        entry.awaiting_initial_check = false;
                        entry.space_guard = None;
                        entry.last_error = Some(format!("Files missing: {}", alert.message));
                        if let (Some(ses), Some(hid)) = (self.session.as_ref(), entry.handle_id) {
                            let _ = ses.pause_torrent(hid);
                        }
                    }
                }
            }
            AlertKind::TorrentChecked => {
                self.on_torrent_checked(id);
            }
            AlertKind::TorrentFinished => {
                // Do NOT mark `ready_to_open` yet; wait for `CacheFlushed`!
                if let Some(entry) = self.torrents.get_mut(&id) {
                    entry.space_guard = None;
                }
            }
            AlertKind::CacheFlushed => {
                self.on_cache_flushed(id);
            }
            AlertKind::StorageMoved => {
                self.apply_storage_moved_alert(id, &alert.message, true);
            }
            AlertKind::StorageMovedFailed => {
                self.apply_storage_moved_failed_alert(id, &alert.message);
            }
            AlertKind::FilePrio => {
                self.note_file_prio_alert(alert.torrent_id);
                // Persist resume data NOW that libtorrent's disk thread has applied
                // the updated file priorities.
                if self
                    .torrents
                    .get(&id)
                    .is_some_and(|e| !e.missing_files && !e.record.deleting)
                {
                    self.request_save_resume_data(
                        alert.torrent_id,
                        resume_flags::IF_CONFIG_CHANGED,
                    );
                }
            }
            AlertKind::FileError => {
                let msg = format!("Disk error: {}", alert.message);
                let is_new = self
                    .torrents
                    .get(&id)
                    .is_none_or(|e| e.last_error.as_deref() != Some(msg.as_str()));
                if let Some(entry) = self.torrents.get_mut(&id) {
                    entry.disk_error = true;
                    entry.last_error = Some(msg.clone());
                }
                if is_new {
                    self.push_notice(msg, true);
                }
            }
            AlertKind::TorrentError => {
                if let Some(entry) = self.torrents.get_mut(&id) {
                    entry.last_error = Some(alert.message);
                }
            }
            AlertKind::TorrentPaused
            | AlertKind::StateChanged
            | AlertKind::TorrentDeleted
            | AlertKind::TorrentDeleteFailed => {}
            _ => {}
        }
    }

    fn on_add_now_metadata_received(&mut self, id: TorrentId, torrent_bytes: Vec<u8>) {
        let Some((old_hid, temp_dir, save_dir, magnet_trackers, mut stop_reason)) =
            self.torrents.get_mut(&id).map(|e| {
                (
                    e.handle_id.take(),
                    e.temp_dir.take(),
                    e.record.save_dir.clone(),
                    e.magnet_trackers.clone(),
                    e.record.stop_reason,
                )
            })
        else {
            return;
        };

        // Remove temporary `upload_mode` preview handle and clean up its temp dir.
        if let Some(hid) = old_hid {
            self.handle_to_torrent.remove(&hid);
            self.pending_resume_saves.remove(&hid);
            self.pending_file_prio_updates.remove(&hid);
            if let Some(ses) = self.session.as_mut() {
                let _ = ses.remove_torrent(hid, false);
            }
        }
        if let Some(td) = temp_dir {
            let _ = fs::remove_dir_all(&td);
        }

        let info = match parse_torrent_bytes(&torrent_bytes) {
            Ok(i) => i,
            Err(err) => {
                if let Some(e) = self.torrents.get_mut(&id) {
                    e.last_error = Some(err.to_string());
                }
                return;
            }
        };

        // Post-metadata duplicate check across BOTH v1 & v2 hashes (catches hybrid magnets!).
        match self.opts.store.find_duplicate(
            info.infohash_v1.as_deref(),
            info.infohash_v2.as_deref(),
            Some(id),
        ) {
            Ok(Some(dup_id)) => {
                let dup_lacks_metadata = self
                    .torrents
                    .get(&dup_id)
                    .is_some_and(|d| !d.record.has_metadata);
                if dup_lacks_metadata {
                    // Remove the sibling unfinished magnet so this row (which now has
                    // full metadata) proceeds without a `libtorrent` duplicate clash.
                    if let Some(mut dup) = self.torrents.remove(&dup_id) {
                        if let Some(dhid) = dup.handle_id.take() {
                            self.handle_to_torrent.remove(&dhid);
                            if let Some(ses) = self.session.as_mut() {
                                let _ = ses.remove_torrent(dhid, false);
                            }
                        }
                        if let Some(dtd) = dup.temp_dir.take() {
                            let _ = fs::remove_dir_all(&dtd);
                        }
                    }
                    self.order.retain(|&x| x != dup_id);
                    let _ = self.opts.store.delete_torrent(dup_id);
                    self.push_notice(
                        format!(
                            "Merged duplicate magnet for '{}': already in your torrent list",
                            info.name
                        ),
                        true,
                    );
                } else {
                    let _ = self.opts.store.delete_torrent(id);
                    self.torrents.remove(&id);
                    self.order.retain(|&x| x != id);
                    self.push_notice(
                        format!(
                            "Removed duplicate magnet '{}': already in your torrent list",
                            info.name
                        ),
                        true,
                    );
                    return;
                }
            }
            Ok(None) => {}
            Err(err) => {
                if let Some(e) = self.torrents.get_mut(&id) {
                    e.last_error = Some(err.to_string());
                }
                return;
            }
        }

        if let Err(err) = fs::create_dir_all(&save_dir) {
            if let Some(e) = self.torrents.get_mut(&id) {
                e.last_error = Some(err.to_string());
            }
            return;
        }

        let sanitized = sanitize_torrent_paths(&info.files);
        let existing = existing_files_at(&save_dir, &sanitized);
        let created_mask: Vec<bool> = existing.iter().map(|&ex| !ex).collect();
        let any_existing = existing.iter().any(|&ex| ex);
        if any_existing {
            stop_reason = StopReason::User;
            self.push_notice(
                format!(
                    "Paused '{}': destination already has existing file(s); resume to seed or verify",
                    info.name
                ),
                true,
            );
        }

        let _ = self
            .opts
            .store
            .strip_paths_from_deleting_rows(&save_dir, &sanitized);
        let _ = self.sync_deleting_rows_from_store();

        let (wanted_files, wanted_bytes) = wanted_files_and_bytes(&save_dir, &sanitized, &[]);
        let mut space_err = None;
        let space_guard = if !stop_reason.is_stopped() {
            match self.opts.space.check_and_reserve_many(
                ReservationKey::Torrent(id.0),
                &save_dir,
                &wanted_files,
                wanted_bytes,
            ) {
                Ok(g) => Some(g),
                Err(err) => {
                    stop_reason = StopReason::User;
                    let msg = map_space_err(err).to_string();
                    self.push_notice(msg.clone(), true);
                    space_err = Some(msg);
                    None
                }
            }
        } else {
            None
        };

        if let Err(err) = self.opts.store.attach_metadata(
            id,
            info.infohash_v1.as_deref(),
            info.infohash_v2.as_deref(),
            &info.name,
            &sanitized,
            &created_mask,
            stop_reason,
            &torrent_bytes,
        ) {
            if let Some(e) = self.torrents.get_mut(&id) {
                e.last_error = Some(err.to_string());
            }
            return;
        }

        self.wait_for_pending_delete_of_hash(
            info.infohash_v1.as_deref(),
            info.infohash_v2.as_deref(),
        );

        let renamed: Vec<(i32, String)> = sanitized
            .iter()
            .map(|f| (f.index, f.relative_path.clone()))
            .collect();
        let disable_pex = !self.settings.enable_pex || info.is_private;
        let mut add_opts = AddTorrentOptions::from_torrent_bytes(torrent_bytes, &save_dir);
        add_opts.renamed_files = renamed;
        add_opts.extra_trackers = magnet_trackers;
        add_opts.disable_pex = disable_pex;
        add_opts.paused = stop_reason.is_stopped();

        let new_hid = match self.ensure_session().and_then(|s| s.add_torrent(&add_opts)) {
            Ok(h) => Some(h),
            Err(err) => {
                space_err = Some(err.to_string());
                None
            }
        };

        if let Some(hid) = new_hid {
            self.handle_to_torrent.insert(hid, id);
        }
        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.record.infohash_v1 = info.infohash_v1;
            entry.record.infohash_v2 = info.infohash_v2.clone();
            entry.record.display_name = info.name;
            entry.record.sanitized_files = sanitized;
            entry.record.created_files_mask = created_mask;
            entry.record.stop_reason = stop_reason;
            entry.record.has_metadata = true;
            entry.handle_id = new_hid;
            entry.space_guard = space_guard;
            entry.comment = info.comment;
            entry.created_by = info.created_by;
            entry.is_private = info.is_private;
            entry.is_v2_or_hybrid = info.infohash_v2.is_some();
            entry.last_error = space_err;
        }
        if let Some(hid) = new_hid {
            self.request_save_resume_data(hid, 0);
        }
    }

    fn apply_storage_moved_alert(&mut self, id: TorrentId, alert_path: &str, request_save: bool) {
        let moved_dir = self
            .torrents
            .get_mut(&id)
            .and_then(|e| e.pending_move_dir.take())
            .unwrap_or_else(|| PathBuf::from(alert_path));
        if let Err(err) = self.opts.store.update_save_dir(id, &moved_dir, None) {
            self.push_notice(format!("Could not save moved folder: {err}"), true);
        } else {
            let hid = self.torrents.get_mut(&id).and_then(|entry| {
                entry.record.save_dir = moved_dir;
                entry.last_error = None;
                entry.handle_id
            });
            if request_save && let Some(hid) = hid {
                self.request_save_resume_data(hid, resume_flags::IF_CONFIG_CHANGED);
            }
        }
    }

    fn apply_storage_moved_failed_alert(&mut self, id: TorrentId, alert_msg: &str) {
        let msg = format!("Could not move torrent files: {alert_msg}");
        self.push_notice(msg.clone(), true);
        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.pending_move_dir = None;
            entry.last_error = Some(msg);
        }
    }

    fn pending_move_count(&self) -> usize {
        self.torrents
            .values()
            .filter(|e| e.pending_move_dir.is_some())
            .count()
    }

    fn on_save_resume_data(&mut self, id: TorrentId, blob: &[u8]) {
        let Some(entry) = self.torrents.get(&id) else {
            return;
        };
        // Never overwrite saved resume data while a torrent is in `Missing files`
        // or still awaiting its initial post-load check!
        if entry.missing_files || entry.record.deleting || entry.awaiting_initial_check {
            return;
        }
        match self.opts.store.save_resume_data(id, blob) {
            Ok(()) => {
                if let Some(e) = self.torrents.get_mut(&id) {
                    e.last_saved_resume_bytes = blob.len() as u64;
                    e.last_saved_total_done = e
                        .last_status
                        .as_ref()
                        .map_or(e.last_saved_total_done, |s| s.total_done.max(0) as u64);
                    e.last_saved_at = Instant::now();
                }
            }
            Err(TorrentError::ResumeDataTooLarge) => {
                // Keep the row intact and advise Force Recheck!
                let msg = TorrentError::ResumeDataTooLarge.to_string();
                self.push_notice(msg.clone(), true);
                if let Some(e) = self.torrents.get_mut(&id) {
                    e.corrupt_resume = true;
                    e.last_error = Some(msg);
                }
            }
            Err(err) => {
                self.push_notice(format!("Could not save torrent progress: {err}"), true);
            }
        }
    }

    fn on_torrent_checked(&mut self, id: TorrentId) {
        let (
            hid,
            awaiting_initial,
            already_missing,
            paused_recheck,
            save_resume_after_check,
            stop_reason,
            save_dir,
            files,
        ) = {
            let Some(entry) = self.torrents.get(&id) else {
                return;
            };
            (
                entry.handle_id,
                entry.awaiting_initial_check,
                entry.missing_files,
                entry.paused_recheck_in_progress,
                entry.save_resume_after_check,
                entry.record.stop_reason,
                entry.record.save_dir.clone(),
                entry.record.sanitized_files.clone(),
            )
        };
        let Some(hid) = hid else {
            return;
        };
        let status = self.session.as_ref().and_then(|s| s.status(hid).ok());

        if already_missing {
            if let Some(ses) = self.session.as_ref() {
                let _ = ses.pause_torrent(hid);
            }
            return;
        }

        if paused_recheck {
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.paused_recheck_in_progress = false;
                entry.save_resume_after_check = false;
                if let Some(st) = &status {
                    entry.last_status = Some(st.clone());
                    entry.ready_to_open = st.is_finished;
                }
            }
            if let Some(ses) = self.session.as_ref() {
                let _ = ses.pause_torrent(hid);
            }
            self.request_save_resume_data(hid, resume_flags::FLUSH_DISK_CACHE);
            return;
        }

        if awaiting_initial {
            let missing_now = !save_dir.exists();

            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.awaiting_initial_check = false;
                if let Some(st) = &status {
                    entry.last_status = Some(st.clone());
                    entry.last_saved_total_done = st.total_done.max(0) as u64;
                    if st.is_finished && !missing_now {
                        entry.ready_to_open = true;
                        entry.space_guard = None;
                    }
                }
                if missing_now {
                    entry.missing_files = true;
                    entry.last_error = Some(format!(
                        "Files missing in {}",
                        entry.record.save_dir.display()
                    ));
                }
            }

            if missing_now {
                if let Some(ses) = self.session.as_ref() {
                    let _ = ses.pause_torrent(hid);
                }
                return;
            }

            // Healthy torrent loaded with `stop_when_ready`: restart if active, keep stopped otherwise.
            if stop_reason == StopReason::None {
                let is_finished = status.as_ref().is_some_and(|st| st.is_finished);
                if !is_finished {
                    let priorities = self.current_file_priorities(id);
                    let (wanted_files, wanted_bytes) =
                        wanted_files_and_bytes(&save_dir, &files, &priorities);
                    match self.opts.space.check_and_reserve_many(
                        ReservationKey::Torrent(id.0),
                        &save_dir,
                        &wanted_files,
                        wanted_bytes,
                    ) {
                        Ok(g) => {
                            if let Some(e) = self.torrents.get_mut(&id) {
                                e.space_guard = Some(g);
                            }
                        }
                        Err(err) => {
                            let msg = map_space_err(err).to_string();
                            self.push_notice(msg.clone(), true);
                            if let Some(e) = self.torrents.get_mut(&id) {
                                e.record.stop_reason = StopReason::User;
                                e.last_error = Some(msg);
                            }
                            let _ = self
                                .opts
                                .store
                                .update_stop_reason(id, StopReason::User, false);
                            return;
                        }
                    }
                }
                if let Some(ses) = self.session.as_ref() {
                    let _ = ses.resume_torrent(hid);
                }
            } else if let Some(ses) = self.session.as_ref() {
                let _ = ses.pause_torrent(hid);
            }
            return;
        }

        // Freshly added torrent (e.g. seeding pre-existing files), Force Recheck on
        // an active torrent, or ChangeSaveFolder reload.
        if let Some(entry) = self.torrents.get_mut(&id) {
            entry.save_resume_after_check = false;
            if let Some(st) = &status {
                entry.last_status = Some(st.clone());
                if st.is_finished {
                    entry.ready_to_open = true;
                    entry.space_guard = None;
                }
            }
        }
        if save_resume_after_check {
            self.request_save_resume_data(hid, resume_flags::FLUSH_DISK_CACHE);
        }
    }

    fn on_cache_flushed(&mut self, id: TorrentId) {
        let Some((hid, missing)) = self
            .torrents
            .get(&id)
            .and_then(|e| e.handle_id.map(|h| (h, e.missing_files)))
        else {
            return;
        };
        let st = self.session.as_ref().and_then(|s| s.status(hid).ok());
        if let Some(st) = st {
            let finished = st.is_finished;
            if let Some(entry) = self.torrents.get_mut(&id) {
                entry.last_status = Some(st);
                if finished {
                    entry.ready_to_open = true;
                    entry.space_guard = None;
                }
            }
            if finished && !missing {
                self.request_save_resume_data(
                    hid,
                    resume_flags::IF_DOWNLOAD_PROGRESS
                        | resume_flags::IF_STATE_CHANGED
                        | resume_flags::IF_COUNTERS_CHANGED,
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Async status updates, timed seeding limits, and resume-data timers
    // -----------------------------------------------------------------------

    fn maybe_post_status_updates(&mut self) {
        if self.session.is_none() || self.status_update_in_flight || self.os_shutdown_prepared {
            return;
        }
        if self.has_active_work()
            || self.has_missing_initial_status()
            || self.last_update_post.elapsed() >= IDLE_STATUS_UPDATE_INTERVAL
        {
            self.post_status_updates_if_ready();
        }
    }

    fn check_timed_seeding_limits(&mut self) {
        self.check_timed_seeding_limits_inner(false);
    }

    /// Queries status ONLY for unpaused finished torrents that have a max-seed-time
    /// cap so 0-peer seeding torrents still stop on schedule when `finished_duration`
    /// elapses, without touching paused torrents.
    fn check_timed_seeding_limits_inner(&mut self, force: bool) {
        if !force && self.last_timed_seed_check.elapsed() < TIMED_SEED_CHECK_INTERVAL {
            return;
        }
        self.last_timed_seed_check = Instant::now();
        let Some(ses) = self.session.as_ref() else {
            return;
        };
        let mut to_stop = Vec::new();
        for &id in &self.order {
            let Some(entry) = self.torrents.get_mut(&id) else {
                continue;
            };
            if entry.record.deleting
                || !entry.record.has_metadata
                || entry.missing_files
                || entry.record.stop_reason != StopReason::None
                || entry.record.ignore_seeding_limits
                || !entry.ready_to_open
            {
                continue;
            }
            let has_time_cap = entry
                .record
                .max_seed_minutes
                .or(self.settings.default_max_seed_minutes)
                .is_some();
            if !has_time_cap {
                continue;
            }
            let Some(hid) = entry.handle_id else {
                continue;
            };
            let Ok(st) = ses.status(hid) else {
                continue;
            };
            if st.is_finished && seeding_limit_reached(entry, &st, &self.settings) {
                to_stop.push((id, hid));
            }
            entry.last_status = Some(st);
            self.snapshots_dirty = true;
        }
        for (id, hid) in to_stop {
            self.stop_for_seeding_limit(id, hid);
        }
    }

    fn maybe_run_periodic_saves(&mut self) {
        if self.session.is_none() {
            return;
        }
        let now = Instant::now();
        let do_periodic = now.saturating_duration_since(self.last_periodic_save)
            >= self.opts.periodic_save_interval;
        let do_counters = now.saturating_duration_since(self.last_counter_save)
            >= self.opts.counter_save_interval;
        if !do_periodic && !do_counters {
            return;
        }
        if do_periodic {
            self.last_periodic_save = now;
        }
        if do_counters {
            self.last_counter_save = now;
        }

        let mut to_save = Vec::new();
        for entry in self.torrents.values() {
            if entry.record.deleting
                || entry.missing_files
                || entry.awaiting_initial_check
                || !entry.record.has_metadata
                || entry.corrupt_resume
            {
                continue;
            }
            let Some(hid) = entry.handle_id else {
                continue;
            };
            if do_counters {
                to_save.push((
                    hid,
                    resume_flags::PERIODIC_MODIFIED | resume_flags::IF_COUNTERS_CHANGED,
                ));
                continue;
            }
            if entry.is_v2_or_hybrid {
                let cur_done = entry
                    .last_status
                    .as_ref()
                    .map_or(0, |s| s.total_done.max(0) as u64);
                let delta = cur_done.saturating_sub(entry.last_saved_total_done);
                let min_delta = entry
                    .last_saved_resume_bytes
                    .saturating_mul(V2_RESUME_WRITE_RATIO);
                let due_by_time = now.saturating_duration_since(entry.last_saved_at)
                    >= self.opts.counter_save_interval;
                if (delta > 0 && delta >= min_delta) || due_by_time {
                    to_save.push((hid, resume_flags::PERIODIC_MODIFIED));
                }
            } else {
                to_save.push((hid, resume_flags::PERIODIC_MODIFIED));
            }
        }

        for (hid, flags) in to_save {
            self.request_save_resume_data(hid, flags);
        }
    }

    fn request_save_resume_data(&mut self, hid: i64, flags: u32) {
        if let Some(ses) = self.session.as_ref()
            && ses.save_resume_data(hid, flags).is_ok()
        {
            *self.pending_resume_saves.entry(hid).or_insert(0) += 1;
        }
    }

    fn note_resume_alert(&mut self, hid: i64) {
        if let Some(n) = self.pending_resume_saves.get_mut(&hid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.pending_resume_saves.remove(&hid);
            }
        }
    }

    fn note_file_prio_alert(&mut self, hid: i64) {
        if let Some(n) = self.pending_file_prio_updates.get_mut(&hid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.pending_file_prio_updates.remove(&hid);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Clean shutdown & reversible Windows OS shutdown
    // -----------------------------------------------------------------------

    fn wait_for_pending_moves_and_prios(&mut self, mode: ShutdownMode, os_deadline: Instant) {
        if self.session.is_none()
            || (self.pending_move_count() == 0 && self.pending_file_prio_updates.is_empty())
        {
            return;
        }
        let mut last_activity = Instant::now();
        let prio_only_deadline = Instant::now() + Duration::from_secs(2);
        while self.pending_move_count() > 0 || !self.pending_file_prio_updates.is_empty() {
            if mode == ShutdownMode::OsShutdown && Instant::now() >= os_deadline {
                break;
            }
            if self.pending_move_count() == 0 && Instant::now() >= prio_only_deadline {
                break;
            }
            if last_activity.elapsed() >= NORMAL_QUIT_INACTIVITY_TIMEOUT {
                break;
            }
            let before_moves = self.pending_move_count();
            let before_prios = self.pending_file_prio_updates.len();
            self.drain_alerts();
            if self.pending_move_count() != before_moves
                || self.pending_file_prio_updates.len() != before_prios
            {
                last_activity = Instant::now();
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn flush_paused_session(
        &mut self,
        ses: &mut TorrentSession,
        mode: ShutdownMode,
        os_deadline: Instant,
    ) {
        // Call `session.pause()` — NOT per-torrent `pause()`, so active torrents
        // keep `stop_reason == StopReason::None`!
        ses.pause_session();

        // Partition live, metadata-present, checked, non-MissingFiles torrents into
        // Priority 1 (`has_download_progress_to_save`) and Priority 2 (rest).
        // Skip `awaiting_initial_check` so an immediate quit with an unplugged drive
        // can never overwrite preserved `resume_data` with 0%.
        let mut priority_progress = Vec::new();
        let mut priority_other = Vec::new();
        for &id in &self.order {
            let Some(entry) = self.torrents.get(&id) else {
                continue;
            };
            if entry.record.deleting
                || entry.missing_files
                || entry.corrupt_resume
                || entry.awaiting_initial_check
                || !entry.record.has_metadata
            {
                continue;
            }
            let Some(hid) = entry.handle_id else {
                continue;
            };
            let has_progress = ses
                .status(hid)
                .is_ok_and(|st| st.has_download_progress_to_save);
            if has_progress {
                priority_progress.push((id, hid));
            } else {
                priority_other.push((id, hid));
            }
        }

        // Save Priority 1 (new download progress) first, then Priority 2 while time remains.
        self.save_resume_batch(ses, &priority_progress, mode, os_deadline);
        if mode == ShutdownMode::NormalQuit || Instant::now() < os_deadline {
            self.save_resume_batch(ses, &priority_other, mode, os_deadline);
        }

        // Allow up to 2 s (capped by remaining OS deadline) for tracker `stopped` announces,
        // still applying any late `StorageMoved` alert so SQLite never misses a finished move.
        let tracker_wait = match mode {
            ShutdownMode::NormalQuit => self.opts.tracker_stop_wait,
            ShutdownMode::OsShutdown => self
                .opts
                .tracker_stop_wait
                .min(os_deadline.saturating_duration_since(Instant::now())),
        };
        if !tracker_wait.is_zero() {
            let wait_end = Instant::now() + tracker_wait;
            while Instant::now() < wait_end {
                for alert in ses.pop_alerts() {
                    self.handle_shutdown_move_alert(&alert);
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn perform_prepare_os_shutdown(&mut self, os_deadline: Instant) {
        if self.os_shutdown_prepared {
            return;
        }
        self.wait_for_pending_moves_and_prios(ShutdownMode::OsShutdown, os_deadline);
        self.drain_alerts();

        if let Some(mut ses) = self.session.take() {
            self.flush_paused_session(&mut ses, ShutdownMode::OsShutdown, os_deadline);
            // Keep session alive so a cancelled Windows shutdown can resume cleanly.
            self.session = Some(ses);
        }
        self.os_shutdown_prepared = true;
    }

    fn perform_recover_canceled_os_shutdown(&mut self) {
        if !self.os_shutdown_prepared {
            return;
        }
        self.os_shutdown_prepared = false;
        if let Some(ses) = self.session.as_mut() {
            ses.resume_session();
            ses.post_torrent_updates();
            self.status_update_in_flight = true;
            self.last_update_post = Instant::now();
        }
        self.snapshots_dirty = true;
        self.details_dirty = true;
        self.publish_snapshots(true);
    }

    fn perform_shutdown(&mut self, mode: ShutdownMode, os_deadline: Instant) {
        // 1. Clean up active magnet previews immediately.
        let preview_ids: Vec<PreviewId> = self.previews.keys().copied().collect();
        for pid in preview_ids {
            self.cleanup_preview(pid);
        }

        // Remove temp dirs of any active "Add now" magnet fetches (their SQLite rows
        // stay intact with no `torrent_metadata` row so next start resumes fetching).
        for entry in self.torrents.values_mut() {
            if !entry.record.has_metadata {
                if let Some(hid) = entry.handle_id.take() {
                    self.handle_to_torrent.remove(&hid);
                    if let Some(ses) = self.session.as_mut() {
                        let _ = ses.remove_torrent(hid, false);
                    }
                }
                if let Some(td) = entry.temp_dir.take() {
                    let _ = fs::remove_dir_all(&td);
                }
            }
        }

        if self.os_shutdown_prepared {
            // `prepare_os_shutdown` already paused the session and flushed resume data.
            if let Some(mut ses) = self.session.take() {
                for alert in ses.pop_alerts() {
                    self.handle_shutdown_move_alert(&alert);
                }
                drop(ses);
            }
        } else {
            self.wait_for_pending_moves_and_prios(mode, os_deadline);
            self.drain_alerts();
            if let Some(mut ses) = self.session.take() {
                self.flush_paused_session(&mut ses, mode, os_deadline);
                drop(ses);
            }
        }

        let mut s = self.shared.lock().expect("shared mutex poisoned");
        s.session_active = false;
        s.listen_port = 0;
    }

    fn handle_shutdown_move_alert(&mut self, alert: &TorrentAlert) {
        let Some(&tid) = self.handle_to_torrent.get(&alert.torrent_id) else {
            return;
        };
        match alert.kind {
            AlertKind::StorageMoved => {
                self.apply_storage_moved_alert(tid, &alert.message, false);
            }
            AlertKind::StorageMovedFailed => {
                self.apply_storage_moved_failed_alert(tid, &alert.message);
            }
            _ => {}
        }
    }

    fn save_resume_batch(
        &mut self,
        ses: &mut TorrentSession,
        batch: &[(TorrentId, i64)],
        mode: ShutdownMode,
        os_deadline: Instant,
    ) {
        if batch.is_empty() {
            return;
        }
        // Track `(TorrentId, remaining_responses)` per handle so we wait past any
        // earlier in-flight `save_resume_data` alerts until the final post-pause save lands.
        let mut outstanding: HashMap<i64, (TorrentId, u32)> = HashMap::new();
        for &(id, hid) in batch {
            if ses
                .save_resume_data(hid, resume_flags::FLUSH_DISK_CACHE)
                .is_ok()
            {
                let prior = self.pending_resume_saves.remove(&hid).unwrap_or(0);
                outstanding.insert(hid, (id, prior + 1));
            }
        }
        let mut last_activity = Instant::now();
        while !outstanding.is_empty() {
            match mode {
                ShutdownMode::NormalQuit => {
                    if last_activity.elapsed() >= NORMAL_QUIT_INACTIVITY_TIMEOUT {
                        break;
                    }
                }
                ShutdownMode::OsShutdown => {
                    if Instant::now() >= os_deadline {
                        break;
                    }
                }
            }
            for alert in ses.pop_alerts() {
                match alert.kind {
                    AlertKind::SaveResumeData => {
                        if let Some((id, rem)) = outstanding.get_mut(&alert.torrent_id) {
                            let tid = *id;
                            *rem = rem.saturating_sub(1);
                            if *rem == 0 {
                                outstanding.remove(&alert.torrent_id);
                            }
                            last_activity = Instant::now();
                            let _ = self.opts.store.save_resume_data(tid, &alert.payload);
                        } else {
                            // Account for alerts belonging to the next batch (e.g. `priority_other`).
                            self.note_resume_alert(alert.torrent_id);
                            if let Some(&tid) = self.handle_to_torrent.get(&alert.torrent_id)
                                && self.torrents.get(&tid).is_some_and(|e| {
                                    !e.missing_files
                                        && !e.record.deleting
                                        && !e.awaiting_initial_check
                                })
                            {
                                let _ = self.opts.store.save_resume_data(tid, &alert.payload);
                            }
                        }
                    }
                    AlertKind::SaveResumeDataFailed => {
                        if let Some((_, rem)) = outstanding.get_mut(&alert.torrent_id) {
                            *rem = rem.saturating_sub(1);
                            if *rem == 0 {
                                outstanding.remove(&alert.torrent_id);
                            }
                            last_activity = Instant::now();
                        } else {
                            self.note_resume_alert(alert.torrent_id);
                        }
                    }
                    AlertKind::StorageMoved | AlertKind::StorageMovedFailed => {
                        self.handle_shutdown_move_alert(&alert);
                        last_activity = Instant::now();
                    }
                    _ => {}
                }
            }
            if !outstanding.is_empty() {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Snapshots & helpers
    // -----------------------------------------------------------------------

    fn is_torrent_active(&self, id: TorrentId) -> bool {
        self.torrents.get(&id).is_some_and(|e| {
            !e.record.deleting
                && (!e.record.stop_reason.is_stopped()
                    || e.awaiting_initial_check
                    || e.paused_recheck_in_progress
                    || e.pending_move_dir.is_some())
        })
    }

    fn publish_snapshots(&mut self, force_details: bool) {
        let now = Instant::now();
        let rebuild_details = match self.selected_id {
            None => self.last_published_details_id.is_some(),
            Some(sel_id) => {
                force_details
                    || self.last_published_details_id != Some(sel_id)
                    || (self.details_dirty
                        && now.saturating_duration_since(self.last_details_refresh)
                            >= DETAILS_REFRESH_INTERVAL)
                    || (self.is_torrent_active(sel_id)
                        && now.saturating_duration_since(self.last_details_refresh)
                            >= ACTIVE_DETAILS_FALLBACK_INTERVAL)
            }
        };

        let rebuild_rows = self.snapshots_dirty || force_details;
        if !rebuild_rows && !rebuild_details {
            return;
        }

        let rows = rebuild_rows.then(|| {
            let mut v = Vec::with_capacity(self.order.len());
            for &id in &self.order {
                if let Some(entry) = self.torrents.get(&id) {
                    v.push(build_snapshot(entry));
                }
            }
            v
        });

        let details = if rebuild_details {
            self.last_details_refresh = now;
            self.last_published_details_id = self.selected_id;
            self.details_dirty = false;
            Some(self.selected_id.and_then(|id| self.build_details(id)))
        } else {
            None
        };

        if rebuild_rows {
            self.snapshots_dirty = false;
        }

        let mut shared = self.shared.lock().expect("shared mutex poisoned");
        if let Some(rows) = rows {
            shared.rows = rows;
        }
        if let Some(details) = details {
            shared.details = details;
        }
    }

    fn build_details(&self, id: TorrentId) -> Option<TorrentDetails> {
        let entry = self.torrents.get(&id)?;
        let (piece_states, file_prog, file_prios, trackers, peers, magnet_uri) =
            if let (Some(ses), Some(hid)) = (self.session.as_ref(), entry.handle_id) {
                (
                    ses.piece_states(hid).unwrap_or_default(),
                    ses.file_progress(hid).unwrap_or_default(),
                    ses.file_priorities(hid).unwrap_or_default(),
                    ses.trackers(hid).unwrap_or_default(),
                    ses.peers(hid).unwrap_or_default(),
                    ses.make_magnet_uri(hid)
                        .ok()
                        .or_else(|| entry.record.magnet_uri.clone())
                        .unwrap_or_default(),
                )
            } else {
                (
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    entry.record.magnet_uri.clone().unwrap_or_default(),
                )
            };

        let files = entry
            .record
            .sanitized_files
            .iter()
            .map(|f| {
                let idx = f.index as usize;
                let done = file_prog.get(idx).copied().unwrap_or(0).max(0) as u64;
                let priority = file_prios
                    .get(idx)
                    .copied()
                    .unwrap_or(file_priority::NORMAL);
                TorrentFileSnapshot {
                    index: f.index,
                    relative_path: f.relative_path.clone(),
                    size: f.size,
                    done,
                    priority,
                }
            })
            .collect();

        Some(TorrentDetails {
            id,
            comment: entry.comment.clone(),
            created_by: entry.created_by.clone(),
            magnet_uri,
            piece_states,
            files,
            trackers,
            peers,
        })
    }

    fn current_file_priorities(&self, id: TorrentId) -> Vec<(i32, u8)> {
        let Some(entry) = self.torrents.get(&id) else {
            return Vec::new();
        };
        let Some(hid) = entry.handle_id else {
            return Vec::new();
        };
        let Some(ses) = self.session.as_ref() else {
            return Vec::new();
        };
        let raw = ses.file_priorities(hid).unwrap_or_default();
        entry
            .record
            .sanitized_files
            .iter()
            .filter_map(|f| {
                let prio = *raw.get(f.index as usize)?;
                Some((f.index, prio))
            })
            .collect()
    }

    fn protected_path_keys(&self, exclude_id: TorrentId) -> Result<HashSet<String>, TorrentError> {
        let mut keys = self.opts.store.active_path_keys(exclude_id)?;
        if let Some(http_fn) = &self.opts.protected_paths {
            for p in http_fn() {
                keys.insert(normalize_path_key(&p));
            }
        }
        Ok(keys)
    }

    fn wait_for_pending_delete_of_hash(&mut self, v1: Option<&str>, v2: Option<&str>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let has_match = self.pending_deletes.values().any(|p| {
                (v1.is_some() && p.infohash_v1.as_deref() == v1)
                    || (v2.is_some() && p.infohash_v2.as_deref() == v2)
            });
            if !has_match {
                return;
            }
            self.drain_alerts();
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn sync_deleting_rows_from_store(&mut self) -> Result<(), TorrentError> {
        let all = self.opts.store.load_all()?;
        let deleting_by_id: HashMap<TorrentId, TorrentRecord> = all
            .into_iter()
            .filter(|r| r.deleting)
            .map(|r| (r.id, r))
            .collect();
        let stale_ids: Vec<TorrentId> = self
            .torrents
            .iter()
            .filter(|&(_, e)| e.record.deleting)
            .map(|(&id, _)| id)
            .collect();
        for id in stale_ids {
            if let Some(updated) = deleting_by_id.get(&id) {
                if let Some(entry) = self.torrents.get_mut(&id) {
                    entry.record = updated.clone();
                }
            } else {
                self.torrents.remove(&id);
                self.order.retain(|&x| x != id);
            }
        }
        Ok(())
    }

    fn push_notice(&self, message: String, is_error: bool) {
        self.shared
            .lock()
            .expect("shared mutex poisoned")
            .notices
            .push(TorrentNotice { message, is_error });
    }
}

fn build_snapshot(entry: &ManagedTorrent) -> TorrentSnapshot {
    let st = entry.last_status.as_ref();
    let state = classify_state(entry, st);
    let total_done = st.map_or(0, |s| s.total_done.max(0) as u64);
    let total_wanted_done = st.map_or(0, |s| s.total_wanted_done.max(0) as u64);
    let total_wanted = st.map_or_else(
        || entry.record.sanitized_files.iter().map(|f| f.size).sum(),
        |s| s.total_wanted.max(0) as u64,
    );
    let all_time_upload = st.map_or(0, |s| s.all_time_upload.max(0) as u64);
    let all_time_download = st.map_or(0, |s| s.all_time_download.max(0) as u64);
    let share_ratio = compute_share_ratio(
        all_time_upload as i64,
        all_time_download as i64,
        total_done as i64,
    );
    let raw_progress = st.map_or(0.0, |s| s.progress);
    let progress = if raw_progress.is_finite() {
        raw_progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let error = entry
        .last_error
        .clone()
        .or_else(|| st.and_then(|s| (!s.error.is_empty()).then(|| s.error.clone())));

    TorrentSnapshot {
        id: entry.record.id,
        name: entry.record.display_name.clone(),
        infohash_v1: entry.record.infohash_v1.clone(),
        infohash_v2: entry.record.infohash_v2.clone(),
        save_dir: entry.record.save_dir.clone(),
        state,
        stop_reason: entry.record.stop_reason,
        ignore_seeding_limits: entry.record.ignore_seeding_limits,
        progress,
        total_done,
        total_wanted_done,
        total_wanted,
        all_time_upload,
        all_time_download,
        share_ratio,
        download_rate_bps: st.map_or(0, |s| s.download_payload_rate.max(0) as u64),
        upload_rate_bps: st.map_or(0, |s| s.upload_payload_rate.max(0) as u64),
        active_duration_secs: st.map_or(0, |s| s.active_duration_secs.max(0) as u64),
        finished_duration_secs: st.map_or(0, |s| s.finished_duration_secs.max(0) as u64),
        seeding_duration_secs: st.map_or(0, |s| s.seeding_duration_secs.max(0) as u64),
        num_seeds: st.map_or(0, |s| s.num_seeds),
        num_peers: st.map_or(0, |s| s.num_peers),
        list_seeds: st.map_or(0, |s| s.list_seeds),
        list_peers: st.map_or(0, |s| s.list_peers),
        num_pieces: st.map_or(0, |s| s.num_pieces),
        total_pieces: st.map_or(0, |s| s.total_pieces),
        is_private: entry.is_private,
        pex_disabled: st.map_or(entry.is_private, |s| s.pex_disabled),
        dht_disabled: st.map_or(entry.is_private, |s| s.dht_disabled),
        lsd_disabled: st.map_or(entry.is_private, |s| s.lsd_disabled),
        has_metadata: entry.record.has_metadata,
        ready_to_open: entry.ready_to_open,
        max_ratio: entry.record.max_ratio,
        max_seed_minutes: entry.record.max_seed_minutes,
        added_at_ms: entry.record.added_at_ms,
        error,
    }
}

fn seeding_limit_reached(
    entry: &ManagedTorrent,
    st: &TorrentStatus,
    settings: &TorrentSettings,
) -> bool {
    let eff_ratio = entry.record.max_ratio.or(settings.default_max_ratio);
    let eff_mins = entry
        .record
        .max_seed_minutes
        .or(settings.default_max_seed_minutes);
    let ratio = compute_share_ratio(st.all_time_upload, st.all_time_download, st.total_done);
    let hit_ratio = eff_ratio.is_some_and(|limit| if limit <= 0.0 { true } else { ratio >= limit });
    // Use `finished_duration_secs` instead of `seeding_duration_secs` because `seeding_duration`
    // stays 0 whenever any file in the torrent is skipped.
    let hit_time = eff_mins
        .is_some_and(|mins| st.finished_duration_secs.max(0) as u64 >= u64::from(mins) * 60);
    hit_ratio || hit_time
}

fn classify_state(entry: &ManagedTorrent, st: Option<&TorrentStatus>) -> TorrentState {
    if entry.record.deleting {
        return TorrentState::Deleting;
    }
    if entry.missing_files {
        return TorrentState::MissingFiles;
    }
    if entry.corrupt_resume {
        return TorrentState::Errored;
    }
    if !entry.record.has_metadata {
        return if entry.record.stop_reason.is_stopped() {
            TorrentState::Paused
        } else {
            TorrentState::FetchingMetadata
        };
    }
    if entry.disk_error && !entry.record.stop_reason.is_stopped() {
        return TorrentState::Errored;
    }
    if let Some(st) = st {
        if !st.error.is_empty() {
            return TorrentState::Errored;
        }
        // libtorrent `state_t`: 1 = checking_files, 7 = checking_resume_data.
        // A newly added `paused && !auto_managed` torrent sits in `state == checking_files`
        // while paused and not actively checking; only report `Checking` when an actual
        // check is running (including while an async paused `force_recheck` is in flight).
        if entry.paused_recheck_in_progress
            || ((st.state == 1 || st.state == 7) && (!st.is_paused || entry.awaiting_initial_check))
        {
            return TorrentState::Checking;
        }
        if entry.record.stop_reason == StopReason::SeedingLimit {
            return TorrentState::Completed;
        }
        if entry.record.stop_reason == StopReason::User {
            return TorrentState::Paused;
        }
        if st.is_paused && st.is_auto_managed {
            return TorrentState::Queued;
        }
        if st.is_finished {
            return if entry.ready_to_open {
                TorrentState::Seeding
            } else {
                // Still flushing final pieces from `pread_disk_io` write-back cache.
                TorrentState::Downloading
            };
        }
        if st.download_payload_rate > 0 {
            return TorrentState::Downloading;
        }
        return TorrentState::Stalled;
    }
    if entry.last_error.is_some() {
        TorrentState::Errored
    } else if entry.record.stop_reason == StopReason::SeedingLimit {
        TorrentState::Completed
    } else if entry.record.stop_reason == StopReason::User {
        TorrentState::Paused
    } else {
        TorrentState::Queued
    }
}

fn wanted_files_and_bytes(
    save_dir: &Path,
    files: &[SanitizedTorrentFile],
    priorities: &[(i32, u8)],
) -> (Vec<PathBuf>, u64) {
    let prio_map: HashMap<i32, u8> = priorities.iter().copied().collect();
    let mut paths = Vec::new();
    let mut total = 0u64;
    for f in files {
        let prio = prio_map
            .get(&f.index)
            .copied()
            .unwrap_or(file_priority::NORMAL);
        if prio == file_priority::SKIP {
            continue;
        }
        paths.push(join_relative(save_dir, &f.relative_path));
        total = total.saturating_add(f.size);
    }
    (paths, total)
}

fn any_expected_file_exists(save_dir: &Path, files: &[SanitizedTorrentFile]) -> bool {
    files
        .iter()
        .any(|f| join_relative(save_dir, &f.relative_path).exists())
}

fn format_delete_failures(outcome: &DeleteOutcome) -> String {
    let names: Vec<String> = outcome
        .failed_files
        .iter()
        .map(|(path, err)| format!("{path} ({err})"))
        .collect();
    format!("Could not delete torrent file(s): {}", names.join(", "))
}

fn map_space_err(err: ndownloader_core::CoreError) -> TorrentError {
    match err {
        ndownloader_core::CoreError::NotEnoughSpace { needed, available } => {
            TorrentError::NotEnoughSpace { needed, available }
        }
        other => TorrentError::Engine(other.to_string()),
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_seed_time_uses_finished_duration_when_seeding_duration_is_zero() {
        let entry = ManagedTorrent {
            record: TorrentRecord {
                id: TorrentId(1),
                infohash_v1: None,
                infohash_v2: None,
                display_name: "partial".into(),
                magnet_uri: None,
                save_dir: PathBuf::from("/tmp"),
                stop_reason: StopReason::None,
                ignore_seeding_limits: false,
                max_ratio: Some(10.0),
                max_seed_minutes: Some(1),
                sanitized_files: Vec::new(),
                created_files_mask: Vec::new(),
                deleting: false,
                added_at_ms: 0,
                has_metadata: true,
            },
            handle_id: None,
            temp_dir: None,
            magnet_trackers: Vec::new(),
            space_guard: None,
            last_status: None,
            comment: String::new(),
            created_by: String::new(),
            is_private: false,
            awaiting_initial_check: false,
            paused_recheck_in_progress: false,
            save_resume_after_check: false,
            missing_files: false,
            corrupt_resume: false,
            disk_error: false,
            ready_to_open: true,
            pending_move_dir: None,
            last_error: None,
            last_saved_resume_bytes: 0,
            last_saved_total_done: 0,
            last_saved_at: Instant::now(),
            is_v2_or_hybrid: false,
        };
        let mut st = TorrentStatus {
            id: 1,
            name: "partial".into(),
            infohash_v1: String::new(),
            infohash_v2: String::new(),
            partfile_name: String::new(),
            save_path: PathBuf::from("/tmp"),
            state: 4,
            progress: 1.0,
            total_done: 1024,
            total_wanted_done: 1024,
            total_wanted: 1024,
            num_pieces: 1,
            total_pieces: 2,
            piece_length: 1024,
            all_time_upload: 0,
            all_time_download: 1024,
            download_payload_rate: 0,
            upload_payload_rate: 0,
            active_duration_secs: 60,
            finished_duration_secs: 59,
            seeding_duration_secs: 0,
            num_seeds: 0,
            num_peers: 0,
            list_seeds: 0,
            list_peers: 0,
            queue_position: -1,
            is_paused: false,
            is_auto_managed: true,
            is_seeding: false,
            is_finished: true,
            has_metadata: true,
            is_private: false,
            is_v2_or_hybrid: false,
            pex_disabled: false,
            dht_disabled: false,
            lsd_disabled: false,
            has_download_progress_to_save: false,
            error: String::new(),
        };
        let settings = TorrentSettings::default();
        assert!(!seeding_limit_reached(&entry, &st, &settings));
        st.finished_duration_secs = 60;
        assert!(
            seeding_limit_reached(&entry, &st, &settings),
            "partial seed with seeding_duration_secs == 0 must stop at finished_duration_secs == 60"
        );
    }
}
