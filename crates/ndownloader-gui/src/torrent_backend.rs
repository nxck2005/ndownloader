//! Thin UI seam over [`ndownloader_torrent::manager::TorrentManager`].
//!
//! Cached reads (`snapshot`, `selected_details`, `take_notices`, `settings`,
//! `select_torrent`) are fast lock reads safe on the GPUI thread. Every
//! blocking/mutating method MUST be invoked off the GPUI UI thread (e.g. via
//! `cx.background_executor().spawn`).

use ndownloader_torrent::TorrentError;
use ndownloader_torrent::manager::{
    AddMagnetNowRequest, AddTorrentRequest, MagnetPreviewState, PreviewId, TorrentDetails,
    TorrentManager, TorrentNotice, TorrentPreview, TorrentSnapshot,
};
use ndownloader_torrent::store::{TorrentId, TorrentSettings};
use std::path::PathBuf;
use std::sync::Arc;

pub trait TorrentBackend: Send + Sync {
    // Fast cached reads / non-blocking notifications:
    fn snapshot(&self) -> Vec<TorrentSnapshot>;
    fn selected_details(&self) -> Option<Arc<TorrentDetails>>;
    fn take_notices(&self) -> Vec<TorrentNotice>;
    fn settings(&self) -> TorrentSettings;
    fn select_torrent(&self, id: Option<TorrentId>);

    // Blocking / mutating calls (always dispatch off the UI thread):
    fn inspect_torrent_bytes(
        &self,
        bytes: Vec<u8>,
        save_dir: PathBuf,
    ) -> Result<TorrentPreview, TorrentError>;
    fn start_magnet_preview(&self, magnet_uri: String) -> Result<PreviewId, TorrentError>;
    fn poll_magnet_preview(
        &self,
        preview_id: PreviewId,
        save_dir: PathBuf,
    ) -> Result<MagnetPreviewState, TorrentError>;
    fn cancel_magnet_preview(&self, preview_id: PreviewId);
    fn add_torrent_bytes(&self, req: AddTorrentRequest) -> Result<TorrentId, TorrentError>;
    fn add_magnet_now(&self, req: AddMagnetNowRequest) -> Result<TorrentId, TorrentError>;
    fn pause(&self, id: TorrentId) -> Result<(), TorrentError>;
    fn resume(&self, id: TorrentId) -> Result<(), TorrentError>;
    fn pause_all(&self) -> Result<(), TorrentError>;
    fn resume_all(&self) -> Result<(), TorrentError>;
    fn force_recheck(&self, id: TorrentId) -> Result<(), TorrentError>;
    fn change_save_folder(&self, id: TorrentId, new_dir: PathBuf) -> Result<(), TorrentError>;
    fn remove(&self, id: TorrentId, delete_files: bool) -> Result<(), TorrentError>;
    fn retry_delete(&self, id: TorrentId) -> Result<(), TorrentError>;
    fn set_file_priorities(
        &self,
        id: TorrentId,
        priorities: Vec<(i32, u8)>,
    ) -> Result<(), TorrentError>;
    fn set_seeding_limits(
        &self,
        id: TorrentId,
        max_ratio: Option<f64>,
        max_seed_minutes: Option<u32>,
    ) -> Result<(), TorrentError>;
    fn set_ignore_seeding_limits(&self, id: TorrentId, ignore: bool) -> Result<(), TorrentError>;
    fn set_torrent_rate_limits(
        &self,
        id: TorrentId,
        download_bps: u64,
        upload_bps: u64,
    ) -> Result<(), TorrentError>;
    fn add_tracker(&self, id: TorrentId, url: String, tier: i32) -> Result<(), TorrentError>;
    fn remove_tracker(&self, id: TorrentId, url: String) -> Result<(), TorrentError>;
    fn update_settings(&self, settings: TorrentSettings) -> Result<(), TorrentError>;
}

impl TorrentBackend for TorrentManager {
    fn snapshot(&self) -> Vec<TorrentSnapshot> {
        TorrentManager::snapshot(self)
    }

    fn selected_details(&self) -> Option<Arc<TorrentDetails>> {
        TorrentManager::selected_details(self)
    }

    fn take_notices(&self) -> Vec<TorrentNotice> {
        TorrentManager::take_notices(self)
    }

    fn settings(&self) -> TorrentSettings {
        TorrentManager::settings(self)
    }

    fn select_torrent(&self, id: Option<TorrentId>) {
        TorrentManager::select_torrent(self, id);
    }

    fn inspect_torrent_bytes(
        &self,
        bytes: Vec<u8>,
        save_dir: PathBuf,
    ) -> Result<TorrentPreview, TorrentError> {
        TorrentManager::inspect_torrent_bytes(self, bytes, save_dir)
    }

    fn start_magnet_preview(&self, magnet_uri: String) -> Result<PreviewId, TorrentError> {
        TorrentManager::start_magnet_preview(self, magnet_uri)
    }

    fn poll_magnet_preview(
        &self,
        preview_id: PreviewId,
        save_dir: PathBuf,
    ) -> Result<MagnetPreviewState, TorrentError> {
        TorrentManager::poll_magnet_preview(self, preview_id, save_dir)
    }

    fn cancel_magnet_preview(&self, preview_id: PreviewId) {
        TorrentManager::cancel_magnet_preview(self, preview_id);
    }

    fn add_torrent_bytes(&self, req: AddTorrentRequest) -> Result<TorrentId, TorrentError> {
        TorrentManager::add_torrent_bytes(self, req)
    }

    fn add_magnet_now(&self, req: AddMagnetNowRequest) -> Result<TorrentId, TorrentError> {
        TorrentManager::add_magnet_now(self, req)
    }

    fn pause(&self, id: TorrentId) -> Result<(), TorrentError> {
        TorrentManager::pause(self, id)
    }

    fn resume(&self, id: TorrentId) -> Result<(), TorrentError> {
        TorrentManager::resume(self, id)
    }

    fn pause_all(&self) -> Result<(), TorrentError> {
        TorrentManager::pause_all(self)
    }

    fn resume_all(&self) -> Result<(), TorrentError> {
        TorrentManager::resume_all(self)
    }

    fn force_recheck(&self, id: TorrentId) -> Result<(), TorrentError> {
        TorrentManager::force_recheck(self, id)
    }

    fn change_save_folder(&self, id: TorrentId, new_dir: PathBuf) -> Result<(), TorrentError> {
        TorrentManager::change_save_folder(self, id, new_dir)
    }

    fn remove(&self, id: TorrentId, delete_files: bool) -> Result<(), TorrentError> {
        TorrentManager::remove(self, id, delete_files)
    }

    fn retry_delete(&self, id: TorrentId) -> Result<(), TorrentError> {
        TorrentManager::retry_delete(self, id)
    }

    fn set_file_priorities(
        &self,
        id: TorrentId,
        priorities: Vec<(i32, u8)>,
    ) -> Result<(), TorrentError> {
        TorrentManager::set_file_priorities(self, id, priorities)
    }

    fn set_seeding_limits(
        &self,
        id: TorrentId,
        max_ratio: Option<f64>,
        max_seed_minutes: Option<u32>,
    ) -> Result<(), TorrentError> {
        TorrentManager::set_seeding_limits(self, id, max_ratio, max_seed_minutes)
    }

    fn set_ignore_seeding_limits(&self, id: TorrentId, ignore: bool) -> Result<(), TorrentError> {
        TorrentManager::set_ignore_seeding_limits(self, id, ignore)
    }

    fn set_torrent_rate_limits(
        &self,
        id: TorrentId,
        download_bps: u64,
        upload_bps: u64,
    ) -> Result<(), TorrentError> {
        TorrentManager::set_torrent_rate_limits(self, id, download_bps, upload_bps)
    }

    fn add_tracker(&self, id: TorrentId, url: String, tier: i32) -> Result<(), TorrentError> {
        TorrentManager::add_tracker(self, id, url, tier)
    }

    fn remove_tracker(&self, id: TorrentId, url: String) -> Result<(), TorrentError> {
        TorrentManager::remove_tracker(self, id, url)
    }

    fn update_settings(&self, settings: TorrentSettings) -> Result<(), TorrentError> {
        TorrentManager::update_settings(self, settings)
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use ndownloader_torrent::file_priority;
    use ndownloader_torrent::manager::{TorrentFileSnapshot, TorrentState};
    use ndownloader_torrent::paths::SanitizedTorrentFile;
    use ndownloader_torrent::store::{StopReason, TorrentStore};
    use ndownloader_torrent::{PeerInfo, TrackerInfo};
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeState {
        pub rows: Vec<TorrentSnapshot>,
        pub details: HashMap<TorrentId, TorrentDetails>,
        pub notices: Vec<TorrentNotice>,
        pub settings: TorrentSettings,
        pub store: Option<TorrentStore>,
        pub selected_id: Option<TorrentId>,
        pub next_id: i64,
        pub next_preview_id: u64,
        pub inspect_result: Option<Result<TorrentPreview, String>>,
        pub preview_states: HashMap<PreviewId, MagnetPreviewState>,
        pub canceled_previews: Vec<PreviewId>,
        pub removed: Vec<(TorrentId, bool)>,
        pub rechecked: Vec<TorrentId>,
        pub retried_deletes: Vec<TorrentId>,
        pub rate_limits: HashMap<TorrentId, (u64, u64)>,
        pub fail_change_folder: Option<String>,
    }

    pub struct FakeTorrentBackend {
        pub state: Mutex<FakeState>,
    }

    impl FakeTorrentBackend {
        pub fn new() -> Self {
            Self {
                state: Mutex::new(FakeState {
                    next_id: 1,
                    next_preview_id: 1,
                    ..FakeState::default()
                }),
            }
        }

        pub fn with_store(store: TorrentStore) -> Self {
            let settings = store.load_settings().unwrap_or_default();
            Self {
                state: Mutex::new(FakeState {
                    settings,
                    store: Some(store),
                    next_id: 1,
                    next_preview_id: 1,
                    ..FakeState::default()
                }),
            }
        }

        pub fn push_row(&self, mut row: TorrentSnapshot, details: TorrentDetails) -> TorrentId {
            let mut s = self.state.lock().unwrap();
            if row.id.0 == 0 {
                row.id = TorrentId(s.next_id);
                s.next_id += 1;
            } else {
                s.next_id = s.next_id.max(row.id.0 + 1);
            }
            let id = row.id;
            let mut d = details;
            d.id = id;
            s.rows.push(row);
            s.details.insert(id, d);
            id
        }

        pub fn sample_snapshot(id: i64, name: &str, state: TorrentState) -> TorrentSnapshot {
            let stop_reason = match state {
                TorrentState::Paused => StopReason::User,
                TorrentState::Completed => StopReason::SeedingLimit,
                _ => StopReason::None,
            };
            let finished = matches!(state, TorrentState::Seeding | TorrentState::Completed);
            TorrentSnapshot {
                id: TorrentId(id),
                name: name.into(),
                infohash_v1: Some(format!("{id:040x}")),
                infohash_v2: None,
                save_dir: PathBuf::from("/tmp/torrents"),
                state,
                stop_reason,
                ignore_seeding_limits: false,
                progress: if finished { 1.0 } else { 0.45 },
                total_done: if finished { 10_000_000 } else { 4_500_000 },
                total_wanted_done: if finished { 10_000_000 } else { 4_500_000 },
                total_wanted: 10_000_000,
                all_time_upload: if finished { 12_000_000 } else { 1_000_000 },
                all_time_download: 10_000_000,
                share_ratio: if finished { 1.2 } else { 0.1 },
                download_rate_bps: if state == TorrentState::Downloading {
                    2_000_000
                } else {
                    0
                },
                upload_rate_bps: if matches!(
                    state,
                    TorrentState::Downloading | TorrentState::Seeding
                ) {
                    512_000
                } else {
                    0
                },
                download_limit_bps: 0,
                upload_limit_bps: 0,
                active_duration_secs: 360,
                finished_duration_secs: if finished { 120 } else { 0 },
                seeding_duration_secs: if finished { 120 } else { 0 },
                num_seeds: 5,
                num_peers: 12,
                list_seeds: 20,
                list_peers: 40,
                num_pieces: if finished { 10 } else { 4 },
                total_pieces: 10,
                is_private: false,
                pex_disabled: false,
                dht_disabled: false,
                lsd_disabled: false,
                has_metadata: state != TorrentState::FetchingMetadata,
                ready_to_open: finished,
                deleting_in_flight: false,
                max_ratio: None,
                max_seed_minutes: None,
                added_at_ms: 1_700_000_000_000,
                error: (state == TorrentState::Errored)
                    .then(|| "Disk write error: permission denied".into()),
            }
        }

        pub fn sample_details(id: i64) -> TorrentDetails {
            TorrentDetails {
                id: TorrentId(id),
                comment: "Test archive".into(),
                created_by: "ndownloader-test".into(),
                magnet_uri: format!("magnet:?xt=urn:btih:{id:040x}&dn=sample"),
                piece_states: vec![1, 1, 1, 1, 0, 0, 0, 0, 0, 0],
                files: vec![
                    TorrentFileSnapshot {
                        index: 0,
                        relative_path: "pack/file_a.bin".into(),
                        size: 6_000_000,
                        done: 4_500_000,
                        priority: file_priority::NORMAL,
                    },
                    TorrentFileSnapshot {
                        index: 1,
                        relative_path: "pack/file_b.bin".into(),
                        size: 4_000_000,
                        done: 0,
                        priority: file_priority::NORMAL,
                    },
                ],
                trackers: vec![TrackerInfo {
                    url: "https://tracker.example/announce".into(),
                    tier: 0,
                    working: true,
                    updating: false,
                    seeds: 18,
                    peers: 33,
                    fails: 0,
                    next_announce_secs: 420,
                    message: String::new(),
                }],
                peers: vec![PeerInfo {
                    endpoint: "198.51.100.4:51413".into(),
                    client: "qBittorrent 5.3.2".into(),
                    flags: 0x05,
                    progress: 0.82,
                    down_speed: 1_500_000,
                    up_speed: 256_000,
                }],
            }
        }
    }

    impl TorrentBackend for FakeTorrentBackend {
        fn snapshot(&self) -> Vec<TorrentSnapshot> {
            self.state.lock().unwrap().rows.clone()
        }

        fn selected_details(&self) -> Option<Arc<TorrentDetails>> {
            let s = self.state.lock().unwrap();
            let id = s.selected_id?;
            s.details.get(&id).cloned().map(Arc::new)
        }

        fn take_notices(&self) -> Vec<TorrentNotice> {
            std::mem::take(&mut self.state.lock().unwrap().notices)
        }

        fn settings(&self) -> TorrentSettings {
            self.state.lock().unwrap().settings.clone()
        }

        fn select_torrent(&self, id: Option<TorrentId>) {
            self.state.lock().unwrap().selected_id = id;
        }

        fn inspect_torrent_bytes(
            &self,
            bytes: Vec<u8>,
            _save_dir: PathBuf,
        ) -> Result<TorrentPreview, TorrentError> {
            let s = self.state.lock().unwrap();
            if let Some(res) = &s.inspect_result {
                return match res {
                    Ok(p) => Ok(p.clone()),
                    Err(msg) => Err(TorrentError::Engine(msg.clone())),
                };
            }
            Ok(TorrentPreview {
                name: "Linux.iso".into(),
                infohash_v1: Some("a".repeat(40)),
                infohash_v2: None,
                total_size: 10_000_000,
                is_private: false,
                comment: String::new(),
                created_by: String::new(),
                trackers: vec!["https://tracker.example/announce".into()],
                files: vec![
                    SanitizedTorrentFile {
                        index: 0,
                        relative_path: "Linux.iso".into(),
                        size: 8_000_000,
                    },
                    SanitizedTorrentFile {
                        index: 1,
                        relative_path: "SHA256SUMS".into(),
                        size: 2_000_000,
                    },
                ],
                existing_files: vec![false, false],
                is_duplicate: false,
                torrent_bytes: bytes,
            })
        }

        fn start_magnet_preview(&self, magnet_uri: String) -> Result<PreviewId, TorrentError> {
            if !magnet_uri.to_ascii_lowercase().starts_with("magnet:?") {
                return Err(TorrentError::Engine("invalid magnet URI".into()));
            }
            let mut s = self.state.lock().unwrap();
            let pid = PreviewId(s.next_preview_id);
            s.next_preview_id += 1;
            s.preview_states
                .entry(pid)
                .or_insert(MagnetPreviewState::Pending);
            Ok(pid)
        }

        fn poll_magnet_preview(
            &self,
            preview_id: PreviewId,
            _save_dir: PathBuf,
        ) -> Result<MagnetPreviewState, TorrentError> {
            let s = self.state.lock().unwrap();
            s.preview_states
                .get(&preview_id)
                .cloned()
                .ok_or_else(|| TorrentError::InvalidState("unknown preview".into()))
        }

        fn cancel_magnet_preview(&self, preview_id: PreviewId) {
            let mut s = self.state.lock().unwrap();
            s.preview_states.remove(&preview_id);
            s.canceled_previews.push(preview_id);
        }

        fn add_torrent_bytes(&self, req: AddTorrentRequest) -> Result<TorrentId, TorrentError> {
            let mut s = self.state.lock().unwrap();
            if let Some(Ok(p)) = &s.inspect_result
                && p.is_duplicate
            {
                return Err(TorrentError::Duplicate);
            }
            let id = TorrentId(s.next_id);
            s.next_id += 1;
            let state = if req.start_paused {
                TorrentState::Paused
            } else {
                TorrentState::Downloading
            };
            let name = match &s.inspect_result {
                Some(Ok(p)) => p.name.clone(),
                _ => "Linux.iso".into(),
            };
            let mut snap = Self::sample_snapshot(id.0, &name, state);
            snap.save_dir = req.save_dir;
            snap.max_ratio = req.max_ratio;
            snap.max_seed_minutes = req.max_seed_minutes;
            let mut details = Self::sample_details(id.0);
            for (idx, prio) in req.file_priorities {
                if let Some(f) = details.files.iter_mut().find(|f| f.index == idx) {
                    f.priority = prio;
                }
            }
            s.rows.push(snap);
            s.details.insert(id, details);
            Ok(id)
        }

        fn add_magnet_now(&self, req: AddMagnetNowRequest) -> Result<TorrentId, TorrentError> {
            if !req.magnet_uri.to_ascii_lowercase().starts_with("magnet:?") {
                return Err(TorrentError::Engine("invalid magnet URI".into()));
            }
            let mut s = self.state.lock().unwrap();
            let id = TorrentId(s.next_id);
            s.next_id += 1;
            let state = if req.start_paused {
                TorrentState::Paused
            } else {
                TorrentState::FetchingMetadata
            };
            let mut snap = Self::sample_snapshot(id.0, "Magnet torrent", state);
            snap.save_dir = req.save_dir;
            snap.has_metadata = false;
            snap.ready_to_open = false;
            let mut details = Self::sample_details(id.0);
            details.magnet_uri = req.magnet_uri;
            details.files.clear();
            details.piece_states.clear();
            s.rows.push(snap);
            s.details.insert(id, details);
            Ok(id)
        }

        fn pause(&self, id: TorrentId) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let row = s
                .rows
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or(TorrentError::NotFound(id))?;
            row.state = TorrentState::Paused;
            row.stop_reason = StopReason::User;
            row.download_rate_bps = 0;
            row.upload_rate_bps = 0;
            Ok(())
        }

        fn resume(&self, id: TorrentId) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let row = s
                .rows
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or(TorrentError::NotFound(id))?;
            if row.stop_reason == StopReason::SeedingLimit {
                row.ignore_seeding_limits = true;
                row.state = TorrentState::Seeding;
            } else if row.ready_to_open {
                row.state = TorrentState::Seeding;
            } else {
                row.state = TorrentState::Downloading;
            }
            row.stop_reason = StopReason::None;
            Ok(())
        }

        fn pause_all(&self) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            for row in &mut s.rows {
                if row.stop_reason == StopReason::None && row.state != TorrentState::Deleting {
                    row.state = TorrentState::Paused;
                    row.stop_reason = StopReason::User;
                    row.download_rate_bps = 0;
                    row.upload_rate_bps = 0;
                }
            }
            Ok(())
        }

        fn resume_all(&self) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            for row in &mut s.rows {
                // Never restart SeedingLimit rows!
                if row.stop_reason == StopReason::User && row.state != TorrentState::MissingFiles {
                    row.stop_reason = StopReason::None;
                    row.state = if row.ready_to_open {
                        TorrentState::Seeding
                    } else {
                        TorrentState::Downloading
                    };
                }
            }
            Ok(())
        }

        fn force_recheck(&self, id: TorrentId) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            if !s.rows.iter().any(|r| r.id == id) {
                return Err(TorrentError::NotFound(id));
            }
            s.rechecked.push(id);
            Ok(())
        }

        fn change_save_folder(&self, id: TorrentId, new_dir: PathBuf) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            if let Some(err) = s.fail_change_folder.clone() {
                return Err(TorrentError::Engine(err));
            }
            let row = s
                .rows
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or(TorrentError::NotFound(id))?;
            row.save_dir = new_dir;
            if row.state == TorrentState::MissingFiles {
                row.state = TorrentState::Checking;
            }
            Ok(())
        }

        fn remove(&self, id: TorrentId, delete_files: bool) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            s.removed.push((id, delete_files));
            s.rows.retain(|r| r.id != id);
            s.details.remove(&id);
            if s.selected_id == Some(id) {
                s.selected_id = None;
            }
            Ok(())
        }

        fn retry_delete(&self, id: TorrentId) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            s.retried_deletes.push(id);
            s.rows.retain(|r| r.id != id);
            s.details.remove(&id);
            Ok(())
        }

        fn set_file_priorities(
            &self,
            id: TorrentId,
            priorities: Vec<(i32, u8)>,
        ) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let det = s.details.get_mut(&id).ok_or(TorrentError::NotFound(id))?;
            for (idx, prio) in priorities {
                if let Some(f) = det.files.iter_mut().find(|f| f.index == idx) {
                    f.priority = prio;
                }
            }
            Ok(())
        }

        fn set_seeding_limits(
            &self,
            id: TorrentId,
            max_ratio: Option<f64>,
            max_seed_minutes: Option<u32>,
        ) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let row = s
                .rows
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or(TorrentError::NotFound(id))?;
            row.max_ratio = max_ratio;
            row.max_seed_minutes = max_seed_minutes;
            row.ignore_seeding_limits = false;
            Ok(())
        }

        fn set_ignore_seeding_limits(
            &self,
            id: TorrentId,
            ignore: bool,
        ) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let row = s
                .rows
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or(TorrentError::NotFound(id))?;
            row.ignore_seeding_limits = ignore;
            Ok(())
        }

        fn set_torrent_rate_limits(
            &self,
            id: TorrentId,
            download_bps: u64,
            upload_bps: u64,
        ) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let row = s
                .rows
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or(TorrentError::NotFound(id))?;
            row.download_limit_bps = download_bps;
            row.upload_limit_bps = upload_bps;
            s.rate_limits.insert(id, (download_bps, upload_bps));
            Ok(())
        }

        fn add_tracker(&self, id: TorrentId, url: String, tier: i32) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let det = s.details.get_mut(&id).ok_or(TorrentError::NotFound(id))?;
            if !det.trackers.iter().any(|t| t.url == url) {
                det.trackers.push(TrackerInfo {
                    url,
                    tier,
                    working: false,
                    updating: true,
                    seeds: -1,
                    peers: -1,
                    fails: 0,
                    next_announce_secs: 0,
                    message: String::new(),
                });
            }
            Ok(())
        }

        fn remove_tracker(&self, id: TorrentId, url: String) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            let det = s.details.get_mut(&id).ok_or(TorrentError::NotFound(id))?;
            det.trackers.retain(|t| t.url != url);
            Ok(())
        }

        fn update_settings(&self, settings: TorrentSettings) -> Result<(), TorrentError> {
            let mut s = self.state.lock().unwrap();
            if let Some(store) = &s.store {
                store.save_settings(&settings)?;
            }
            s.settings = settings;
            Ok(())
        }
    }
}
