#[cxx::bridge(namespace = "ndownloader_lt")]
pub mod bridge {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum DiskIoMode {
        Pread = 0,
        Mmap = 1,
        Posix = 2,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum EncryptionModeFfi {
        Prefer = 0,
        Require = 1,
        Disable = 2,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum TorrentFormat {
        V1Only = 0,
        V2Only = 1,
        Hybrid = 2,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum AlertKind {
        MetadataReceived = 0,
        SaveResumeData = 1,
        SaveResumeDataFailed = 2,
        FastresumeRejected = 3,
        TorrentDeleted = 4,
        TorrentDeleteFailed = 5,
        StorageMoved = 6,
        StorageMovedFailed = 7,
        TorrentFinished = 8,
        TorrentChecked = 9,
        TorrentError = 10,
        StateChanged = 11,
        TorrentPaused = 12,
        CacheFlushed = 13,
        FilePrio = 14,
        FileError = 15,
        StateUpdate = 16,
    }

    #[derive(Clone, Debug)]
    pub struct SessionConfigFfi {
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
        pub encryption_mode: EncryptionModeFfi,
        pub active_downloads: i32,
        pub active_seeds: i32,
        pub active_limit: i32,
        pub apply_rate_limits_to_local_network: bool,
        pub allow_multiple_connections_per_ip: bool,
    }

    #[derive(Clone, Debug)]
    pub struct RenamedFileFfi {
        pub index: i32,
        pub path: String,
    }

    #[derive(Clone, Debug)]
    pub struct FilePriorityFfi {
        pub index: i32,
        pub priority: u8,
    }

    #[derive(Clone, Debug)]
    pub struct AddTorrentParamsFfi {
        pub torrent_bytes: Vec<u8>,
        pub magnet_uri: String,
        pub resume_data: Vec<u8>,
        pub save_dir: String,
        pub upload_mode: bool,
        pub stop_when_ready: bool,
        pub paused: bool,
        pub disable_pex: bool,
        pub renamed_files: Vec<RenamedFileFfi>,
        pub file_priorities: Vec<FilePriorityFfi>,
        pub extra_trackers: Vec<String>,
    }

    #[derive(Clone, Debug)]
    pub struct TorrentStatusFfi {
        pub id: i64,
        pub name: String,
        pub infohash_v1: String,
        pub infohash_v2: String,
        pub partfile_name: String,
        pub save_path: String,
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

    #[derive(Clone, Debug)]
    pub struct AlertRecordFfi {
        pub kind: AlertKind,
        pub torrent_id: i64,
        pub error_code: i32,
        pub is_not_modified: bool,
        pub is_missing_file: bool,
        pub message: String,
        pub payload: Vec<u8>,
    }

    #[derive(Clone, Debug)]
    pub struct PoppedAlertsFfi {
        pub alerts: Vec<AlertRecordFfi>,
        pub status_updates: Vec<TorrentStatusFfi>,
        pub has_state_update: bool,
    }

    #[derive(Clone, Debug)]
    pub struct ParsedFileFfi {
        pub index: i32,
        pub raw_path: String,
        pub size: u64,
    }

    #[derive(Clone, Debug)]
    pub struct ParsedTorrentFfi {
        pub name: String,
        pub infohash_v1: String,
        pub infohash_v2: String,
        pub total_size: u64,
        pub piece_length: i32,
        pub num_pieces: i32,
        pub is_private: bool,
        pub comment: String,
        pub created_by: String,
        pub trackers: Vec<String>,
        pub files: Vec<ParsedFileFfi>,
    }

    #[derive(Clone, Debug)]
    pub struct ParsedMagnetFfi {
        pub display_name: String,
        pub infohash_v1: String,
        pub infohash_v2: String,
        pub trackers: Vec<String>,
    }

    #[derive(Clone, Debug)]
    pub struct TrackerInfoFfi {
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

    #[derive(Clone, Debug)]
    pub struct PeerInfoFfi {
        pub endpoint: String,
        pub client: String,
        pub flags: u32,
        pub progress: f32,
        pub down_speed: i32,
        pub up_speed: i32,
    }

    #[derive(Clone, Copy, Debug)]
    pub struct RateLimitsFfi {
        pub download_bps: i32,
        pub upload_bps: i32,
    }

    unsafe extern "C++" {
        include!("bridge.hpp");

        type SessionBridge;

        fn create_session(cfg: &SessionConfigFfi) -> Result<UniquePtr<SessionBridge>>;
        fn apply_settings(self: Pin<&mut SessionBridge>, cfg: &SessionConfigFfi, disable_pex: bool);
        fn listen_port(self: &SessionBridge) -> u16;
        fn add_torrent(self: Pin<&mut SessionBridge>, params: &AddTorrentParamsFfi) -> Result<i64>;
        fn connect_peer(self: &SessionBridge, id: i64, ip: &str, port: u16) -> Result<()>;
        fn status(self: &SessionBridge, id: i64) -> Result<TorrentStatusFfi>;
        fn pause_session(self: Pin<&mut SessionBridge>);
        fn resume_session(self: Pin<&mut SessionBridge>);
        fn pause_torrent(self: &SessionBridge, id: i64) -> Result<()>;
        fn resume_torrent(self: &SessionBridge, id: i64) -> Result<()>;
        fn force_recheck(self: &SessionBridge, id: i64, keep_stopped: bool) -> Result<()>;
        fn move_storage(self: &SessionBridge, id: i64, new_dir: &str) -> Result<()>;
        fn save_resume_data(self: &SessionBridge, id: i64, flags: u32) -> Result<()>;
        fn remove_torrent(
            self: Pin<&mut SessionBridge>,
            id: i64,
            delete_partfile: bool,
        ) -> Result<()>;
        fn set_file_priorities(
            self: &SessionBridge,
            id: i64,
            priorities: &[FilePriorityFfi],
        ) -> Result<()>;
        fn file_progress(self: &SessionBridge, id: i64) -> Result<Vec<i64>>;
        fn file_priorities(self: &SessionBridge, id: i64) -> Result<Vec<u8>>;
        fn piece_states(self: &SessionBridge, id: i64) -> Result<Vec<u8>>;
        fn trackers(self: &SessionBridge, id: i64) -> Result<Vec<TrackerInfoFfi>>;
        fn add_tracker(self: &SessionBridge, id: i64, url: &str, tier: i32) -> Result<()>;
        fn remove_tracker(self: &SessionBridge, id: i64, url: &str) -> Result<()>;
        fn peers(self: &SessionBridge, id: i64) -> Result<Vec<PeerInfoFfi>>;
        fn make_magnet_uri(self: &SessionBridge, id: i64) -> Result<String>;
        fn set_torrent_rate_limits(
            self: &SessionBridge,
            id: i64,
            download_bps: i32,
            upload_bps: i32,
        ) -> Result<()>;
        fn torrent_rate_limits(self: &SessionBridge, id: i64) -> Result<RateLimitsFfi>;
        fn post_torrent_updates(self: &SessionBridge);
        fn pop_alerts_batch(self: Pin<&mut SessionBridge>) -> PoppedAlertsFfi;

        fn parse_torrent_bytes(bytes: &[u8]) -> Result<ParsedTorrentFfi>;
        fn parse_magnet_uri(uri: &str) -> Result<ParsedMagnetFfi>;

        fn create_torrent_bytes(
            root_path: &str,
            piece_size: i32,
            format: TorrentFormat,
            is_private: bool,
        ) -> Result<Vec<u8>>;
    }
}
