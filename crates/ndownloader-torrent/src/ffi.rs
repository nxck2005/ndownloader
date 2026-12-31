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
        pub apply_rate_limits_to_local_network: bool,
        pub allow_multiple_connections_per_ip: bool,
    }

    #[derive(Clone, Debug)]
    pub struct RenamedFileFfi {
        pub index: i32,
        pub path: String,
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

    #[derive(Clone, Debug)]
    pub struct AlertRecordFfi {
        pub kind: AlertKind,
        pub torrent_id: i64,
        pub error_code: i32,
        pub is_not_modified: bool,
        pub message: String,
        pub payload: Vec<u8>,
    }

    unsafe extern "C++" {
        include!("bridge.hpp");

        type SessionBridge;

        fn create_session(cfg: &SessionConfigFfi) -> Result<UniquePtr<SessionBridge>>;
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
        fn pop_alerts(self: Pin<&mut SessionBridge>) -> Vec<AlertRecordFfi>;

        fn create_torrent_bytes(
            root_path: &str,
            piece_size: i32,
            format: TorrentFormat,
            is_private: bool,
        ) -> Result<Vec<u8>>;
    }
}
