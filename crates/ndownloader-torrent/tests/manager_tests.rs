//! Real-`libtorrent` integration & reliability tests for `TorrentManager` (P2-M1).
//!
//! All tests run 100% offline on `127.0.0.1` against the statically linked
//! `libtorrent-rasterbar` 2.1.3+ engine and real SQLite persistence.

use ndownloader_core::DownloadId;
use ndownloader_core::file::{ReservationKey, SpaceReservations};
use ndownloader_torrent::manager::{
    AddMagnetNowRequest, AddTorrentRequest, MagnetPreviewState, ShutdownMode, TorrentManager,
    TorrentManagerOptions, TorrentSnapshot, TorrentState,
};
use ndownloader_torrent::paths::SanitizedTorrentFile;
use ndownloader_torrent::store::{
    NewTorrentRecord, StopReason, TorrentId, TorrentSettings, TorrentStore,
};
use ndownloader_torrent::{
    TorrentError, TorrentFormat, create_torrent_bytes, file_priority, parse_torrent_bytes,
};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x1234_5678_9abc_def0;
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&b[..n]);
    }
    out
}

fn open_store(dir: &Path) -> TorrentStore {
    TorrentStore::open(&dir.join("torrents.sqlite")).expect("open TorrentStore")
}

fn open_loopback_manager(root: &Path, name: &str) -> (TorrentManager, PathBuf) {
    let data_dir = root.join(name);
    let store = open_store(&data_dir);
    let opts =
        TorrentManagerOptions::loopback(store, data_dir.join("previews"), SpaceReservations::new());
    let mgr = TorrentManager::new(opts).expect("create TorrentManager");
    (mgr, data_dir)
}

fn wait_until<T>(timeout: Duration, desc: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {desc}");
        thread::sleep(Duration::from_millis(30));
    }
}

fn snap_of(mgr: &TorrentManager, id: TorrentId) -> Option<TorrentSnapshot> {
    mgr.snapshot().into_iter().find(|r| r.id == id)
}

/// Builds a minimal valid BitTorrent v1 `.torrent` with custom (potentially
/// malicious or duplicate-cased) multi-file path segments.
fn build_custom_v1_torrent(
    root_name: &str,
    files: &[(&[&str], &[u8])],
    piece_len: usize,
) -> Vec<u8> {
    // Minimal SHA-1 (RFC 3174) so we need zero extra test dependencies.
    fn sha1(data: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [
            0x6745_2301,
            0xefcd_ab89,
            0x98ba_dcfe,
            0x1032_5476,
            0xc3d2_e1f0,
        ];
        let mut msg = data.to_vec();
        let bit_len = (data.len() as u64) * 8;
        msg.push(0x80);
        while (msg.len() % 64) != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for block in msg.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    block[4 * i],
                    block[4 * i + 1],
                    block[4 * i + 2],
                    block[4 * i + 3],
                ]);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                    20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdcu32),
                    _ => (b ^ c ^ d, 0xca62_c1d6u32),
                };
                let temp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn bstr(buf: &mut Vec<u8>, s: &[u8]) {
        buf.extend_from_slice(s.len().to_string().as_bytes());
        buf.push(b':');
        buf.extend_from_slice(s);
    }

    let mut concat = Vec::new();
    for &(_, data) in files {
        concat.extend_from_slice(data);
    }
    let mut pieces = Vec::new();
    for chunk in concat.chunks(piece_len) {
        pieces.extend_from_slice(&sha1(chunk));
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"d4:infod5:filesl");
    for &(segs, data) in files {
        out.extend_from_slice(b"d6:lengthi");
        out.extend_from_slice(data.len().to_string().as_bytes());
        out.extend_from_slice(b"e4:pathl");
        for seg in segs {
            bstr(&mut out, seg.as_bytes());
        }
        out.extend_from_slice(b"ee");
    }
    out.extend_from_slice(b"e4:name");
    bstr(&mut out, root_name.as_bytes());
    out.extend_from_slice(b"12:piece lengthi");
    out.extend_from_slice(piece_len.to_string().as_bytes());
    out.extend_from_slice(b"e6:pieces");
    bstr(&mut out, &pieces);
    out.extend_from_slice(b"ee");
    out
}

#[test]
fn lazy_session_startup_and_inspect_do_not_start_libtorrent() {
    let tmp = TempDir::new().unwrap();
    let payload_dir = tmp.path().join("src");
    fs::create_dir_all(&payload_dir).unwrap();
    let file_path = payload_dir.join("hello.bin");
    fs::write(&file_path, pattern_bytes(64 * 1024, 1)).unwrap();
    let torrent =
        create_torrent_bytes(&file_path, 32 * 1024, TorrentFormat::V1Only, false).unwrap();

    let (mgr, data_dir) = open_loopback_manager(tmp.path(), "mgr");
    assert!(
        !mgr.is_session_active(),
        "empty store must not start lt::session"
    );

    let dl_dir = tmp.path().join("dl");
    let preview = mgr
        .inspect_torrent_bytes(torrent.clone(), &dl_dir)
        .expect("inspect");
    assert_eq!(preview.name, "hello.bin");
    assert!(!preview.is_duplicate);
    assert_eq!(preview.files.len(), 1);
    assert!(
        !mgr.is_session_active(),
        "inspecting .torrent must not start lt::session"
    );

    let mut req = AddTorrentRequest::new(torrent, &dl_dir);
    req.start_paused = true;
    let id = mgr.add_torrent_bytes(req).expect("add");
    assert!(mgr.is_session_active(), "adding torrent must start session");

    mgr.remove(id, false).expect("remove");
    mgr.shutdown(ShutdownMode::NormalQuit);

    // Reopen with 0 rows -> session stays inactive again.
    let store2 = open_store(&data_dir);
    let mgr2 = TorrentManager::new(TorrentManagerOptions::loopback(
        store2,
        data_dir.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    assert!(!mgr2.is_session_active());

    // Starting a magnet preview activates the session lazily.
    let parsed = parse_torrent_bytes(&preview.torrent_bytes).unwrap();
    let magnet = format!("magnet:?xt=urn:btih:{}", parsed.infohash_v1.unwrap());
    let pid = mgr2.start_magnet_preview(magnet).expect("start preview");
    assert!(mgr2.is_session_active());
    mgr2.cancel_magnet_preview(pid);
    mgr2.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn multi_file_loopback_transfer_selective_skip_priorities_cache_flushed_and_details() {
    let tmp = TempDir::new().unwrap();
    let seed_root = tmp.path().join("seed");
    let pkg = seed_root.join("bundle");
    fs::create_dir_all(pkg.join("sub")).unwrap();

    let bytes_a = pattern_bytes(128 * 1024, 11);
    let bytes_b = pattern_bytes(128 * 1024, 22);
    let bytes_c = pattern_bytes(128 * 1024, 33);
    fs::write(pkg.join("a.bin"), &bytes_a).unwrap();
    fs::write(pkg.join("sub").join("b.bin"), &bytes_b).unwrap();
    fs::write(pkg.join("sub").join("skip.bin"), &bytes_c).unwrap();

    let torrent = create_torrent_bytes(&pkg, 32 * 1024, TorrentFormat::Hybrid, false).unwrap();
    let parsed = parse_torrent_bytes(&torrent).unwrap();
    assert_eq!(parsed.files.len(), 3);
    let idx_a = parsed
        .files
        .iter()
        .find(|f| f.raw_path.ends_with("a.bin"))
        .unwrap()
        .index;
    let idx_skip = parsed
        .files
        .iter()
        .find(|f| f.raw_path.ends_with("skip.bin"))
        .unwrap()
        .index;

    let (seeder, _) = open_loopback_manager(tmp.path(), "seeder");
    let mut seed_req = AddTorrentRequest::new(torrent.clone(), &seed_root);
    seed_req.max_ratio = Some(10.0);
    let seed_id = seeder.add_torrent_bytes(seed_req).unwrap();
    wait_until(Duration::from_secs(15), "seeder ready", || {
        seeder.refresh_now();
        snap_of(&seeder, seed_id).filter(|s| s.ready_to_open && s.state == TorrentState::Seeding)
    });

    let (leecher, _) = open_loopback_manager(tmp.path(), "leecher");
    let dl_root = tmp.path().join("dl");
    let mut req = AddTorrentRequest::new(torrent, &dl_root);
    req.file_priorities = vec![
        (idx_a, file_priority::HIGH),
        (idx_skip, file_priority::SKIP),
    ];
    let dl_id = leecher.add_torrent_bytes(req).unwrap();
    leecher.select_torrent(Some(dl_id));
    leecher
        .connect_peer(dl_id, "127.0.0.1", seeder.listen_port())
        .unwrap();

    // Wait for `CacheFlushed` (`ready_to_open == true`) with skip.bin skipped.
    wait_until(
        Duration::from_secs(20),
        "partial finish + CacheFlushed",
        || {
            leecher.refresh_now();
            snap_of(&leecher, dl_id)
                .filter(|s| s.ready_to_open && s.total_wanted_done >= 256 * 1024)
        },
    );

    assert_eq!(fs::read(dl_root.join("bundle/a.bin")).unwrap(), bytes_a);
    assert_eq!(fs::read(dl_root.join("bundle/sub/b.bin")).unwrap(), bytes_b);
    assert!(
        !dl_root.join("bundle/sub/skip.bin").exists(),
        "skipped file must not be created on disk"
    );

    // Verify inspector details (files, pieces, trackers add/remove, magnet URI).
    leecher
        .add_tracker(dl_id, "http://127.0.0.1:9191/announce", 0)
        .unwrap();
    leecher.refresh_now();
    let details = leecher.selected_details().expect("details");
    assert_eq!(details.id, dl_id);
    assert_eq!(details.files.len(), 3);
    assert!(details.magnet_uri.starts_with("magnet:?"));
    assert!(!details.piece_states.is_empty());
    assert!(
        details
            .files
            .iter()
            .any(|f| f.index == idx_skip && f.priority == file_priority::SKIP)
    );
    assert!(
        details
            .files
            .iter()
            .any(|f| f.index == idx_a && f.priority == file_priority::HIGH)
    );
    assert!(
        details
            .trackers
            .iter()
            .any(|t| t.url == "http://127.0.0.1:9191/announce")
    );

    leecher
        .remove_tracker(dl_id, "http://127.0.0.1:9191/announce")
        .unwrap();
    leecher.refresh_now();
    let details2 = leecher.selected_details().unwrap();
    assert!(
        !details2
            .trackers
            .iter()
            .any(|t| t.url == "http://127.0.0.1:9191/announce")
    );

    // Un-skip skip.bin -> clears `ready_to_open` immediately until the second `CacheFlushed` arrives.
    leecher
        .set_file_priorities(dl_id, vec![(idx_skip, file_priority::NORMAL)])
        .unwrap();
    assert!(
        !snap_of(&leecher, dl_id).unwrap().ready_to_open,
        "un-skipping a file must clear ready_to_open until new pieces flush"
    );
    let _ = leecher.connect_peer(dl_id, "127.0.0.1", seeder.listen_port());
    wait_until(Duration::from_secs(20), "full finish after un-skip", || {
        leecher.refresh_now();
        snap_of(&leecher, dl_id).filter(|s| s.ready_to_open && s.total_done >= (384 * 1024) as u64)
    });
    assert_eq!(
        fs::read(dl_root.join("bundle/sub/skip.bin")).unwrap(),
        bytes_c
    );

    leecher.shutdown(ShutdownMode::NormalQuit);
    seeder.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn private_torrent_bep27_never_enables_dht_pex_or_lsd_even_after_settings_toggle() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let p1 = src.join("priv.bin");
    let p2 = src.join("pub.bin");
    fs::write(&p1, pattern_bytes(64 * 1024, 5)).unwrap();
    fs::write(&p2, pattern_bytes(64 * 1024, 6)).unwrap();

    let priv_bytes = create_torrent_bytes(&p1, 32 * 1024, TorrentFormat::V1Only, true).unwrap();
    let pub_bytes = create_torrent_bytes(&p2, 32 * 1024, TorrentFormat::V1Only, false).unwrap();

    let (mgr, _) = open_loopback_manager(tmp.path(), "bep27");
    let mut settings = TorrentSettings {
        enable_pex: true,
        ..Default::default()
    };
    mgr.update_settings(settings.clone()).unwrap();

    let priv_id = mgr
        .add_torrent_bytes(AddTorrentRequest::new(priv_bytes, &src))
        .unwrap();
    let pub_id = mgr
        .add_torrent_bytes(AddTorrentRequest::new(pub_bytes, &src))
        .unwrap();

    let (s_priv, s_pub) = wait_until(Duration::from_secs(10), "initial statuses", || {
        mgr.refresh_now();
        let a = snap_of(&mgr, priv_id)?;
        let b = snap_of(&mgr, pub_id)?;
        if a.total_pieces > 0 && b.total_pieces > 0 {
            Some((a, b))
        } else {
            None
        }
    });
    assert!(s_priv.is_private);
    assert!(s_priv.pex_disabled);
    assert!(s_priv.dht_disabled);
    assert!(s_priv.lsd_disabled);
    assert!(!s_pub.is_private);
    assert!(!s_pub.pex_disabled);

    // Disable PEX globally -> both disable PEX.
    settings.enable_pex = false;
    mgr.update_settings(settings.clone()).unwrap();
    mgr.refresh_now();
    assert!(snap_of(&mgr, priv_id).unwrap().pex_disabled);
    assert!(snap_of(&mgr, pub_id).unwrap().pex_disabled);

    // Re-enable PEX globally -> public torrent enables PEX, private stays disabled!
    settings.enable_pex = true;
    mgr.update_settings(settings).unwrap();
    mgr.refresh_now();
    let s_priv2 = snap_of(&mgr, priv_id).unwrap();
    let s_pub2 = snap_of(&mgr, pub_id).unwrap();
    assert!(
        s_priv2.pex_disabled && s_priv2.dht_disabled && s_priv2.lsd_disabled,
        "BEP-27 private torrent must never re-enable PEX/DHT/LSD"
    );
    assert!(!s_pub2.pex_disabled);

    mgr.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn pause_restart_resume_keeps_verified_pieces_and_paused_force_recheck_stays_paused() {
    let tmp = TempDir::new().unwrap();
    let seed_root = tmp.path().join("seed");
    let pkg = seed_root.join("twofiles");
    fs::create_dir_all(&pkg).unwrap();
    let data1 = pattern_bytes(512 * 1024, 41);
    let data2 = pattern_bytes(512 * 1024, 42);
    fs::write(pkg.join("part1.bin"), &data1).unwrap();
    fs::write(pkg.join("part2.bin"), &data2).unwrap();

    let torrent = create_torrent_bytes(&pkg, 64 * 1024, TorrentFormat::V1Only, false).unwrap();
    let parsed = parse_torrent_bytes(&torrent).unwrap();
    let idx2 = parsed
        .files
        .iter()
        .find(|f| f.raw_path.ends_with("part2.bin"))
        .unwrap()
        .index;

    let (seeder, _) = open_loopback_manager(tmp.path(), "seeder");
    let mut seed_req = AddTorrentRequest::new(torrent.clone(), &seed_root);
    seed_req.max_ratio = Some(10.0);
    let seed_id = seeder.add_torrent_bytes(seed_req).unwrap();
    wait_until(Duration::from_secs(15), "seeder ready", || {
        seeder.refresh_now();
        snap_of(&seeder, seed_id).filter(|s| s.ready_to_open)
    });

    let dl_root = tmp.path().join("dl");
    let (leecher, leecher_data) = open_loopback_manager(tmp.path(), "leecher");
    let mut req = AddTorrentRequest::new(torrent, &dl_root);
    req.file_priorities = vec![(idx2, file_priority::SKIP)];
    let id = leecher.add_torrent_bytes(req).unwrap();
    leecher
        .connect_peer(id, "127.0.0.1", seeder.listen_port())
        .unwrap();

    wait_until(Duration::from_secs(20), "part1 finished", || {
        leecher.refresh_now();
        snap_of(&leecher, id).filter(|s| s.ready_to_open && s.total_done >= (512 * 1024) as u64)
    });

    // Un-skip part2 while paused so total_wanted = 1 MiB, total_done = 512 KiB.
    leecher.pause(id).unwrap();
    leecher
        .set_file_priorities(id, vec![(idx2, file_priority::NORMAL)])
        .unwrap();
    leecher.refresh_now();
    let before_restart = snap_of(&leecher, id).unwrap();
    assert_eq!(before_restart.stop_reason, StopReason::User);
    assert_eq!(before_restart.state, TorrentState::Paused);
    leecher.shutdown(ShutdownMode::NormalQuit);

    // Restart and verify it stays Paused with its 512 KiB intact (does NOT auto-restart).
    let store2 = open_store(&leecher_data);
    let leecher2 = TorrentManager::new(TorrentManagerOptions::loopback(
        store2,
        leecher_data.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    let after_restart = wait_until(Duration::from_secs(10), "paused after restart", || {
        leecher2.refresh_now();
        snap_of(&leecher2, id).filter(|s| s.state == TorrentState::Paused && s.total_done > 0)
    });
    assert_eq!(after_restart.stop_reason, StopReason::User);
    assert_eq!(after_restart.total_done, 512 * 1024);
    assert_eq!(
        after_restart.total_wanted,
        1024 * 1024,
        "un-skipped part2 priority must survive shutdown"
    );

    // Give it 350ms to confirm `!auto_managed` keeps it paused.
    thread::sleep(Duration::from_millis(350));
    leecher2.refresh_now();
    assert_eq!(snap_of(&leecher2, id).unwrap().state, TorrentState::Paused);

    // Force Recheck while paused: stays Checking while `paused_recheck_in_progress` is true,
    // then returns to Paused once `TorrentChecked` arrives with all 512 KiB kept.
    leecher2.force_recheck(id).unwrap();
    let after_recheck = wait_until(Duration::from_secs(15), "paused recheck done", || {
        leecher2.refresh_now();
        snap_of(&leecher2, id)
            .filter(|s| s.state == TorrentState::Paused && s.total_done == 512 * 1024)
    });
    assert_eq!(after_recheck.stop_reason, StopReason::User);

    // Resume and finish part2.
    leecher2.resume(id).unwrap();
    leecher2
        .connect_peer(id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(Duration::from_secs(20), "full 1 MiB done", || {
        leecher2.refresh_now();
        snap_of(&leecher2, id).filter(|s| s.ready_to_open && s.total_done >= (1024 * 1024) as u64)
    });
    assert_eq!(fs::read(dl_root.join("twofiles/part1.bin")).unwrap(), data1);
    assert_eq!(fs::read(dl_root.join("twofiles/part2.bin")).unwrap(), data2);

    leecher2.shutdown(ShutdownMode::NormalQuit);
    seeder.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn missing_files_preserves_resume_refuses_recheck_and_supports_restore_or_change_folder() {
    let tmp = TempDir::new().unwrap();
    let save_dir = tmp.path().join("drive_a");
    fs::create_dir_all(&save_dir).unwrap();
    let data = pattern_bytes(512 * 1024, 55);
    let file_path = save_dir.join("movie.bin");
    fs::write(&file_path, &data).unwrap();

    let torrent =
        create_torrent_bytes(&file_path, 64 * 1024, TorrentFormat::V1Only, false).unwrap();

    let (mgr, data_dir) = open_loopback_manager(tmp.path(), "mgr");
    let mut req = AddTorrentRequest::new(torrent, &save_dir);
    req.max_ratio = Some(10.0);
    let id = mgr.add_torrent_bytes(req).unwrap();
    wait_until(Duration::from_secs(15), "seeding ready", || {
        mgr.refresh_now();
        snap_of(&mgr, id).filter(|s| s.ready_to_open && s.total_done == 512 * 1024)
    });
    mgr.shutdown(ShutdownMode::NormalQuit);

    // Record exact saved resume_data blob before unplugging.
    let saved_resume_before = open_store(&data_dir)
        .load_resume_data(id)
        .unwrap()
        .expect("resume_data must be saved on shutdown");

    // Simulate deleted file while `save_dir` STILL exists (exercises `FastresumeRejected` + `is_missing_file`).
    let backup_dir = tmp.path().join("moved_away");
    fs::create_dir_all(&backup_dir).unwrap();
    fs::rename(&file_path, backup_dir.join("movie.bin")).unwrap();

    // Restart with very fast periodic/counter timers to prove MissingFiles NEVER clobbers resume_data.
    let store2 = open_store(&data_dir);
    let mut opts2 = TorrentManagerOptions::loopback(
        store2,
        data_dir.join("previews"),
        SpaceReservations::new(),
    );
    opts2.periodic_save_interval = Duration::from_millis(120);
    opts2.counter_save_interval = Duration::from_millis(150);
    let mgr2 = TorrentManager::new(opts2).unwrap();

    wait_until(Duration::from_secs(10), "MissingFiles state", || {
        mgr2.refresh_now();
        snap_of(&mgr2, id).filter(|s| s.state == TorrentState::MissingFiles)
    });

    // Let periodic and counter save timers tick while missing.
    thread::sleep(Duration::from_millis(350));
    mgr2.refresh_now();

    // Force Recheck and Resume must BOTH be refused while missing!
    assert!(matches!(
        mgr2.force_recheck(id),
        Err(TorrentError::MissingFiles(_))
    ));
    assert!(matches!(
        mgr2.resume(id),
        Err(TorrentError::MissingFiles(_))
    ));
    mgr2.shutdown(ShutdownMode::NormalQuit);

    let saved_resume_after = open_store(&data_dir)
        .load_resume_data(id)
        .unwrap()
        .expect("resume_data still present");
    assert_eq!(
        saved_resume_before, saved_resume_after,
        "MissingFiles must NEVER overwrite saved resume_data"
    );

    // Part A: Restore files and call Resume -> recovers to 100% Seeding.
    let store3 = open_store(&data_dir);
    let mgr3 = TorrentManager::new(TorrentManagerOptions::loopback(
        store3,
        data_dir.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    wait_until(Duration::from_secs(10), "MissingFiles again", || {
        mgr3.refresh_now();
        snap_of(&mgr3, id).filter(|s| s.state == TorrentState::MissingFiles)
    });
    fs::create_dir_all(&save_dir).unwrap();
    fs::copy(backup_dir.join("movie.bin"), &file_path).unwrap();
    mgr3.resume(id).unwrap();
    wait_until(Duration::from_secs(15), "recovered after restore", || {
        mgr3.refresh_now();
        snap_of(&mgr3, id).filter(|s| {
            s.state == TorrentState::Seeding && s.ready_to_open && s.total_done == 512 * 1024
        })
    });
    mgr3.shutdown(ShutdownMode::NormalQuit);

    // Part B: Delete `save_dir` again, enter MissingFiles, then ChangeSaveFolder to `backup_dir`
    // (which ALREADY has `movie.bin`) -> must mark `movie.bin` pre-existing so delete keeps it!
    fs::remove_dir_all(&save_dir).unwrap();
    let store4 = open_store(&data_dir);
    let mgr4 = TorrentManager::new(TorrentManagerOptions::loopback(
        store4,
        data_dir.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    wait_until(
        Duration::from_secs(10),
        "MissingFiles before folder change",
        || {
            mgr4.refresh_now();
            snap_of(&mgr4, id).filter(|s| s.state == TorrentState::MissingFiles)
        },
    );
    mgr4.change_save_folder(id, &backup_dir).unwrap();
    wait_until(Duration::from_secs(15), "seeding in backup_dir", || {
        mgr4.refresh_now();
        snap_of(&mgr4, id).filter(|s| {
            s.state == TorrentState::Seeding
                && s.save_dir == backup_dir
                && s.total_done == 512 * 1024
        })
    });
    let _ = mgr4.take_notices();
    mgr4.remove(id, true).unwrap();
    wait_until(Duration::from_secs(10), "removed from list", || {
        mgr4.refresh_now();
        snap_of(&mgr4, id).is_none().then_some(())
    });
    assert!(
        backup_dir.join("movie.bin").exists(),
        "pre-existing file in new save folder must be kept on delete"
    );
    assert_eq!(fs::read(backup_dir.join("movie.bin")).unwrap(), data);
    let notices = mgr4.take_notices();
    assert!(
        notices.iter().any(|n| n.message.contains("kept 1")),
        "expected kept-file notice, got: {notices:?}"
    );
    mgr4.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn move_storage_fail_if_exist_refuses_overwrite_and_succeeds_to_clean_dir() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("dir_a");
    let dir_b = tmp.path().join("dir_b");
    let dir_c = tmp.path().join("dir_c");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    let payload = pattern_bytes(128 * 1024, 61);
    fs::write(dir_a.join("pack.bin"), &payload).unwrap();
    fs::write(dir_b.join("pack.bin"), b"USER_SENTINEL_DO_NOT_OVERWRITE").unwrap();

    let torrent = create_torrent_bytes(
        &dir_a.join("pack.bin"),
        32 * 1024,
        TorrentFormat::V1Only,
        false,
    )
    .unwrap();

    let (mgr, data_dir) = open_loopback_manager(tmp.path(), "mover");
    let mut req = AddTorrentRequest::new(torrent, &dir_a);
    req.max_ratio = Some(10.0);
    let id = mgr.add_torrent_bytes(req).unwrap();
    wait_until(Duration::from_secs(15), "seeding before move", || {
        mgr.refresh_now();
        snap_of(&mgr, id).filter(|s| s.ready_to_open)
    });

    // Moving onto colliding `dir_b` must FAIL without overwriting `dir_b/pack.bin`!
    mgr.change_save_folder(id, &dir_b).unwrap();
    let failed_snap = wait_until(Duration::from_secs(10), "move failed error", || {
        mgr.refresh_now();
        snap_of(&mgr, id).filter(|s| s.error.is_some())
    });
    assert_eq!(failed_snap.save_dir, dir_a);
    assert_eq!(
        fs::read(dir_b.join("pack.bin")).unwrap(),
        b"USER_SENTINEL_DO_NOT_OVERWRITE"
    );

    // Moving to empty `dir_c` succeeds and updates SQLite `save_dir`.
    mgr.change_save_folder(id, &dir_c).unwrap();
    wait_until(Duration::from_secs(10), "move succeeded", || {
        mgr.refresh_now();
        snap_of(&mgr, id).filter(|s| s.save_dir == dir_c && s.error.is_none())
    });
    assert_eq!(fs::read(dir_c.join("pack.bin")).unwrap(), payload);
    mgr.shutdown(ShutdownMode::NormalQuit);

    let recs = open_store(&data_dir).load_all().unwrap();
    assert_eq!(recs[0].save_dir, dir_c);
}

#[test]
fn ratio_autostop_preexisting_seed_keep_seeding_override_and_pause_resume_all() {
    let tmp = TempDir::new().unwrap();
    let seed_dir = tmp.path().join("seed");
    fs::create_dir_all(&seed_dir).unwrap();
    let data1 = pattern_bytes(256 * 1024, 71);
    let data2 = pattern_bytes(128 * 1024, 72);
    fs::write(seed_dir.join("one.bin"), &data1).unwrap();
    fs::write(seed_dir.join("two.bin"), &data2).unwrap();

    let t1 = create_torrent_bytes(
        &seed_dir.join("one.bin"),
        32 * 1024,
        TorrentFormat::V1Only,
        false,
    )
    .unwrap();
    let t2 = create_torrent_bytes(
        &seed_dir.join("two.bin"),
        32 * 1024,
        TorrentFormat::V1Only,
        false,
    )
    .unwrap();

    let (seeder, seeder_data) = open_loopback_manager(tmp.path(), "seeder");
    // Default ratio is 1.0 (`TorrentSettings::default().default_max_ratio == Some(1.0)`).
    let id1 = seeder
        .add_torrent_bytes(AddTorrentRequest::new(t1.clone(), &seed_dir))
        .unwrap();
    let id2 = seeder
        .add_torrent_bytes(AddTorrentRequest::new(t2, &seed_dir))
        .unwrap();

    // Seeding pre-existing files (`all_time_download == 0`) must start at ratio 0.0 and NOT stop!
    wait_until(Duration::from_secs(15), "both seeding", || {
        seeder.refresh_now();
        let s1 = snap_of(&seeder, id1)?;
        let s2 = snap_of(&seeder, id2)?;
        (s1.state == TorrentState::Seeding && s2.state == TorrentState::Seeding).then_some(())
    });
    thread::sleep(Duration::from_millis(300));
    seeder.refresh_now();
    let s1_pre = snap_of(&seeder, id1).unwrap();
    assert_eq!(s1_pre.state, TorrentState::Seeding);
    assert_eq!(s1_pre.share_ratio, 0.0);

    // Leecher downloads 100% of `one.bin` -> seeder reaches ratio >= 1.0 and auto-stops!
    let (leecher, _) = open_loopback_manager(tmp.path(), "leecher");
    let dl_dir = tmp.path().join("dl");
    let dl_id = leecher
        .add_torrent_bytes(AddTorrentRequest::new(t1, &dl_dir))
        .unwrap();
    leecher
        .connect_peer(dl_id, "127.0.0.1", seeder.listen_port())
        .unwrap();

    wait_until(Duration::from_secs(20), "leecher done", || {
        leecher.refresh_now();
        snap_of(&leecher, dl_id).filter(|s| s.ready_to_open)
    });
    let s1_stopped = wait_until(Duration::from_secs(15), "seeder hit ratio 1.0", || {
        seeder.refresh_now();
        snap_of(&seeder, id1).filter(|s| s.state == TorrentState::Completed)
    });
    assert_eq!(s1_stopped.stop_reason, StopReason::SeedingLimit);
    assert!(s1_stopped.share_ratio >= 1.0);
    leecher.shutdown(ShutdownMode::NormalQuit);

    // `pause_all()` must pause `id2` (`User`) WITHOUT overwriting `id1` (`SeedingLimit`).
    seeder.pause_all().unwrap();
    seeder.refresh_now();
    assert_eq!(
        snap_of(&seeder, id1).unwrap().stop_reason,
        StopReason::SeedingLimit
    );
    assert_eq!(snap_of(&seeder, id2).unwrap().stop_reason, StopReason::User);
    seeder.shutdown(ShutdownMode::NormalQuit);

    // Restart and run `resume_all()` -> ONLY `id2` resumes; `id1` stays `Completed`!
    let store2 = open_store(&seeder_data);
    let seeder2 = TorrentManager::new(TorrentManagerOptions::loopback(
        store2,
        seeder_data.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    wait_until(Duration::from_secs(10), "restored states", || {
        seeder2.refresh_now();
        let s1 = snap_of(&seeder2, id1)?;
        let s2 = snap_of(&seeder2, id2)?;
        (s1.state == TorrentState::Completed && s2.state == TorrentState::Paused).then_some(())
    });
    let s1_restarted = snap_of(&seeder2, id1).unwrap();
    assert!(
        s1_restarted.all_time_upload >= 256 * 1024 && s1_restarted.share_ratio >= 1.0,
        "lifetime upload counter and ratio must survive restart: {s1_restarted:?}"
    );
    seeder2.resume_all().unwrap();
    wait_until(
        Duration::from_secs(10),
        "id2 resumed, id1 still completed",
        || {
            seeder2.refresh_now();
            let s1 = snap_of(&seeder2, id1)?;
            let s2 = snap_of(&seeder2, id2)?;
            (s2.state == TorrentState::Seeding && s1.state == TorrentState::Completed).then_some(())
        },
    );

    // Manual `resume(id1)` sets `ignore_seeding_limits = true` and keeps it seeding!
    seeder2.resume(id1).unwrap();
    wait_until(Duration::from_secs(10), "id1 keep-seeding", || {
        seeder2.refresh_now();
        snap_of(&seeder2, id1)
            .filter(|s| s.state == TorrentState::Seeding && s.ignore_seeding_limits)
    });
    thread::sleep(Duration::from_millis(350));
    seeder2.refresh_now();
    let s1_keep = snap_of(&seeder2, id1).unwrap();
    assert_eq!(s1_keep.state, TorrentState::Seeding);
    assert!(s1_keep.ignore_seeding_limits);

    // Setting a new higher cap clears `ignore_seeding_limits`.
    seeder2.set_seeding_limits(id1, Some(5.0), None).unwrap();
    seeder2.refresh_now();
    let s1_new_cap = snap_of(&seeder2, id1).unwrap();
    assert!(!s1_new_cap.ignore_seeding_limits);
    assert_eq!(s1_new_cap.max_ratio, Some(5.0));

    seeder2.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn sanitized_paths_reject_traversal_and_resolve_case_duplicates_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let b1 = pattern_bytes(64 * 1024, 81);
    let b2 = pattern_bytes(64 * 1024, 82);
    let b3 = pattern_bytes(64 * 1024, 83);
    let torrent = build_custom_v1_torrent(
        "weird_pkg",
        &[
            (&["..", "..", "escaped.bin"], &b1),
            (&["Dup.bin"], &b2),
            (&["dup.bin"], &b3),
        ],
        32 * 1024,
    );

    let (seeder, _) = open_loopback_manager(tmp.path(), "seeder");
    let seed_dir = tmp.path().join("seed_box").join("inner");
    fs::create_dir_all(&seed_dir).unwrap();
    let preview = seeder
        .inspect_torrent_bytes(torrent.clone(), &seed_dir)
        .unwrap();
    assert_eq!(preview.files.len(), 3);
    assert!(
        preview
            .files
            .iter()
            .all(|f| !f.relative_path.contains("..")),
        "sanitized paths must never contain traversal: {:?}",
        preview.files
    );
    // Write source files at the exact sanitized paths so seeder hashes to 100%.
    for (file, bytes) in preview.files.iter().zip([&b1, &b2, &b3]) {
        let p = seed_dir.join(&file.relative_path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    let mut seed_req = AddTorrentRequest::new(torrent.clone(), &seed_dir);
    seed_req.max_ratio = Some(10.0);
    let seed_id = seeder.add_torrent_bytes(seed_req).unwrap();
    wait_until(Duration::from_secs(15), "sanitized seeder ready", || {
        seeder.refresh_now();
        snap_of(&seeder, seed_id).filter(|s| s.ready_to_open)
    });

    let dl_parent = tmp.path().join("dl_box");
    let dl_dir = dl_parent.join("target");
    fs::create_dir_all(&dl_dir).unwrap();
    let (leecher, _) = open_loopback_manager(tmp.path(), "leecher");
    let dl_id = leecher
        .add_torrent_bytes(AddTorrentRequest::new(torrent, &dl_dir))
        .unwrap();
    leecher
        .connect_peer(dl_id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(Duration::from_secs(20), "sanitized leecher done", || {
        leecher.refresh_now();
        snap_of(&leecher, dl_id).filter(|s| s.ready_to_open)
    });

    // Nothing may have escaped outside `dl_dir`.
    assert!(!dl_parent.join("escaped.bin").exists());
    assert!(!tmp.path().join("escaped.bin").exists());
    // Every sanitized path exists inside `dl_dir` with exact bytes (distinct case-duplicate files).
    for (file, bytes) in preview.files.iter().zip([&b1, &b2, &b3]) {
        let got = fs::read(dl_dir.join(&file.relative_path)).unwrap();
        assert_eq!(&got, bytes, "mismatch on {}", file.relative_path);
    }

    leecher.shutdown(ShutdownMode::NormalQuit);
    seeder.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn safe_delete_preserves_preexisting_shared_http_readded_and_cleans_startup_parts() {
    let tmp = TempDir::new().unwrap();

    // 1. Pre-existing + created mix + HTTP protected path.
    let save_dir = tmp.path().join("dl_safe");
    let pkg = save_dir.join("mix");
    fs::create_dir_all(&pkg).unwrap();
    let keep_bytes = pattern_bytes(64 * 1024, 91);
    let del_bytes = pattern_bytes(64 * 1024, 92);
    let http_bytes = pattern_bytes(64 * 1024, 93);
    fs::write(pkg.join("keep.bin"), &keep_bytes).unwrap();
    fs::write(pkg.join("del.bin"), &del_bytes).unwrap();
    fs::write(pkg.join("http_owned.bin"), &http_bytes).unwrap();

    let torrent = create_torrent_bytes(&pkg, 32 * 1024, TorrentFormat::V1Only, false).unwrap();

    // Download into a separate folder where `keep.bin` already exists before adding,
    // and `http_owned.bin` is claimed by an HTTP download via `protected_paths`.
    let (seeder, _) = open_loopback_manager(tmp.path(), "seeder");
    let mut seed_req = AddTorrentRequest::new(torrent.clone(), &save_dir);
    seed_req.max_ratio = Some(10.0);
    let sid = seeder.add_torrent_bytes(seed_req).unwrap();
    wait_until(Duration::from_secs(15), "seeder ready", || {
        seeder.refresh_now();
        snap_of(&seeder, sid).filter(|s| s.ready_to_open)
    });

    let dl2 = tmp.path().join("dl2");
    fs::create_dir_all(dl2.join("mix")).unwrap();
    fs::write(dl2.join("mix/keep.bin"), &keep_bytes).unwrap();

    let http_protected_path = dl2.join("mix/http_owned.bin");
    let protected_clone = http_protected_path.clone();
    let leech_data = tmp.path().join("leech_safe");
    let store = open_store(&leech_data);
    let mut opts = TorrentManagerOptions::loopback(
        store,
        leech_data.join("previews"),
        SpaceReservations::new(),
    );
    opts.protected_paths = Some(Arc::new(move || {
        let mut s = HashSet::new();
        s.insert(protected_clone.clone());
        s
    }));
    let leecher = TorrentManager::new(opts).unwrap();
    let lid = leecher
        .add_torrent_bytes(AddTorrentRequest::new(torrent.clone(), &dl2))
        .unwrap();
    leecher
        .connect_peer(lid, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(Duration::from_secs(20), "leecher finished", || {
        leecher.refresh_now();
        snap_of(&leecher, lid).filter(|s| s.ready_to_open)
    });

    let _ = leecher.take_notices();
    leecher.remove(lid, true).unwrap();
    wait_until(Duration::from_secs(10), "row deleted", || {
        leecher.refresh_now();
        snap_of(&leecher, lid).is_none().then_some(())
    });

    assert!(
        !dl2.join("mix/del.bin").exists(),
        "unshared created file must be deleted"
    );
    assert!(
        dl2.join("mix/keep.bin").exists(),
        "pre-existing file must be kept"
    );
    assert!(
        http_protected_path.exists(),
        "HTTP-claimed file must be kept"
    );
    let notices = leecher.take_notices();
    assert!(
        notices.iter().any(|n| n.message.contains("kept 2")),
        "expected kept 2 notice, got {notices:?}"
    );
    leecher.shutdown(ShutdownMode::NormalQuit);
    seeder.shutdown(ShutdownMode::NormalQuit);

    // 2. Startup `deleting = 1` recovery removes leftover `.{best}.parts` + created files,
    //    AND re-adding while a `deleting = 1` row exists strips overlapping paths!
    let crash_data = tmp.path().join("crash_recovery");
    let crash_dir = tmp.path().join("crash_dir");
    fs::create_dir_all(&crash_dir).unwrap();
    let leftover_file = crash_dir.join("stale.bin");
    let leftover_parts = crash_dir.join(".0123456789abcdef0123456789abcdef01234567.parts");
    fs::write(&leftover_file, b"stale").unwrap();
    fs::write(&leftover_parts, b"parts").unwrap();

    let crash_store = open_store(&crash_data);
    let cid = crash_store
        .insert_torrent(&NewTorrentRecord {
            infohash_v1: Some("0123456789abcdef0123456789abcdef01234567".into()),
            infohash_v2: None,
            display_name: "stale".into(),
            magnet_uri: None,
            save_dir: crash_dir.clone(),
            stop_reason: StopReason::User,
            ignore_seeding_limits: false,
            max_ratio: None,
            max_seed_minutes: None,
            sanitized_files: vec![SanitizedTorrentFile {
                index: 0,
                relative_path: "stale.bin".into(),
                size: 5,
            }],
            created_files_mask: vec![true],
            torrent_data: Some(b"dummy".to_vec()),
        })
        .unwrap();
    crash_store.mark_deleting(cid).unwrap();
    drop(crash_store);

    let crash_mgr = TorrentManager::new(TorrentManagerOptions::loopback(
        open_store(&crash_data),
        crash_data.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    assert!(crash_mgr.snapshot().is_empty());
    assert!(
        !leftover_file.exists(),
        "startup recovery deletes stale file"
    );
    assert!(
        !leftover_parts.exists(),
        "startup recovery deletes leftover .parts file"
    );
    crash_mgr.shutdown(ShutdownMode::NormalQuit);

    // 3. Locked / unremovable file keeps `deleting = 1`, surfaces filename, succeeds on `retry_delete`
    //    AND if the same torrent is re-added while another `deleting = 1` row is stuck, its files stay safe!
    let lock_dir = tmp.path().join("lock_dir");
    fs::create_dir_all(&lock_dir).unwrap();
    let lock_payload = pattern_bytes(64 * 1024, 99);
    let lock_src = tmp.path().join("lock_src");
    fs::create_dir_all(&lock_src).unwrap();
    fs::write(lock_src.join("locked.bin"), &lock_payload).unwrap();
    let lock_torrent = create_torrent_bytes(
        &lock_src.join("locked.bin"),
        32 * 1024,
        TorrentFormat::V1Only,
        false,
    )
    .unwrap();
    let lock_parsed = parse_torrent_bytes(&lock_torrent).unwrap();

    // Seed an active `deleting = 1` row with `locked.bin` created and simulate a locked file.
    let lock_data = tmp.path().join("lock_mgr");
    let lock_store = open_store(&lock_data);
    let stuck_id = lock_store
        .insert_torrent(&NewTorrentRecord {
            infohash_v1: lock_parsed.infohash_v1.clone(),
            infohash_v2: None,
            display_name: "locked.bin".into(),
            magnet_uri: None,
            save_dir: lock_dir.clone(),
            stop_reason: StopReason::User,
            ignore_seeding_limits: false,
            max_ratio: None,
            max_seed_minutes: None,
            sanitized_files: vec![SanitizedTorrentFile {
                index: 0,
                relative_path: "locked.bin".into(),
                size: lock_payload.len() as u64,
            }],
            created_files_mask: vec![true],
            torrent_data: Some(lock_torrent.clone()),
        })
        .unwrap();
    lock_store.mark_deleting(stuck_id).unwrap();
    drop(lock_store);

    fs::write(lock_dir.join("locked.bin"), &lock_payload).unwrap();

    // Platform-appropriate lock: on Unix make parent dir read-only (unless running as root);
    // on Windows open the file with `share_mode(0)` so DeleteFile fails with sharing violation.
    #[cfg(unix)]
    let lock_guard = {
        use std::os::unix::fs::PermissionsExt;
        // Skip only if running as root (UID 0 bypasses dir mode bits).
        let is_root = fs::metadata("/proc/self")
            .ok()
            .and_then(|_| std::env::var("USER").ok())
            .is_some_and(|u| u == "root");
        if is_root {
            None
        } else {
            fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o555)).unwrap();
            Some(lock_dir.clone())
        }
    };
    #[cfg(windows)]
    let lock_guard = {
        use std::os::windows::fs::OpenOptionsExt;
        let f = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(lock_dir.join("locked.bin"))
            .unwrap();
        Some(f)
    };

    if let Some(guard) = lock_guard {
        let lock_mgr = TorrentManager::new(TorrentManagerOptions::loopback(
            open_store(&lock_data),
            lock_data.join("previews"),
            SpaceReservations::new(),
        ))
        .unwrap();
        let stuck = snap_of(&lock_mgr, stuck_id).expect("stuck deleting row kept");
        assert_eq!(stuck.state, TorrentState::Deleting);
        assert!(
            stuck
                .error
                .as_deref()
                .is_some_and(|e| e.contains("locked.bin")),
            "error must name the locked file: {:?}",
            stuck.error
        );

        // Unlock and retry delete -> deletes file and removes row cleanly!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(guard, fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        drop(guard);

        lock_mgr.retry_delete(stuck_id).unwrap();
        assert!(snap_of(&lock_mgr, stuck_id).is_none());
        assert!(!lock_dir.join("locked.bin").exists());
        lock_mgr.shutdown(ShutdownMode::NormalQuit);
    }

    // Re-add while a `deleting = 1` row is stuck with `created = true` strips the overlapping
    // path so retrying/restarting NEVER deletes the re-added torrent's file!
    let readd_data = tmp.path().join("readd_mgr");
    let readd_dir = tmp.path().join("readd_dir");
    fs::create_dir_all(&readd_dir).unwrap();
    fs::write(readd_dir.join("locked.bin"), &lock_payload).unwrap();
    let readd_store = open_store(&readd_data);
    let old_id = readd_store
        .insert_torrent(&NewTorrentRecord {
            infohash_v1: lock_parsed.infohash_v1.clone(),
            infohash_v2: None,
            display_name: "locked.bin".into(),
            magnet_uri: None,
            save_dir: readd_dir.clone(),
            stop_reason: StopReason::User,
            ignore_seeding_limits: false,
            max_ratio: None,
            max_seed_minutes: None,
            sanitized_files: vec![SanitizedTorrentFile {
                index: 0,
                relative_path: "locked.bin".into(),
                size: lock_payload.len() as u64,
            }],
            created_files_mask: vec![true],
            torrent_data: Some(lock_torrent.clone()),
        })
        .unwrap();
    readd_store.mark_deleting(old_id).unwrap();
    drop(readd_store);

    #[cfg(unix)]
    let readd_lock = {
        use std::os::unix::fs::PermissionsExt;
        let is_root = std::env::var("USER").ok().is_some_and(|u| u == "root");
        if is_root {
            None
        } else {
            fs::set_permissions(&readd_dir, fs::Permissions::from_mode(0o555)).unwrap();
            Some(readd_dir.clone())
        }
    };
    #[cfg(windows)]
    let readd_lock = {
        use std::os::windows::fs::OpenOptionsExt;
        Some(
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(readd_dir.join("locked.bin"))
                .unwrap(),
        )
    };

    if let Some(rlock) = readd_lock {
        let readd_mgr = TorrentManager::new(TorrentManagerOptions::loopback(
            open_store(&readd_data),
            readd_data.join("previews"),
            SpaceReservations::new(),
        ))
        .unwrap();
        assert_eq!(
            snap_of(&readd_mgr, old_id).unwrap().state,
            TorrentState::Deleting
        );

        // Unlock before re-adding: `add_torrent_bytes` must strip `locked.bin` from `old_id`!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(rlock, fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        drop(rlock);

        let mut r2 = AddTorrentRequest::new(lock_torrent, &readd_dir);
        r2.start_paused = true;
        let new_id = readd_mgr
            .add_torrent_bytes(r2)
            .expect("re-adding over stuck deleting = 1 row must succeed");
        assert_ne!(old_id, new_id);
        assert!(
            snap_of(&readd_mgr, old_id).is_none(),
            "old deleting = 1 row with no remaining unshared files must be removed"
        );
        readd_mgr.shutdown(ShutdownMode::NormalQuit);

        // Restart confirms `locked.bin` survived intact and `new_id` is still present.
        let readd_mgr2 = TorrentManager::new(TorrentManagerOptions::loopback(
            open_store(&readd_data),
            readd_data.join("previews"),
            SpaceReservations::new(),
        ))
        .unwrap();
        assert!(snap_of(&readd_mgr2, new_id).is_some());
        assert_eq!(
            fs::read(readd_dir.join("locked.bin")).unwrap(),
            lock_payload
        );
        readd_mgr2.shutdown(ShutdownMode::NormalQuit);
    }
}

#[test]
fn magnet_preview_and_add_now_survive_restart_catch_hybrid_duplicate_and_pause_existing() {
    let tmp = TempDir::new().unwrap();
    let seed_dir = tmp.path().join("seed_hyb");
    fs::create_dir_all(&seed_dir).unwrap();
    let payload = pattern_bytes(128 * 1024, 105);
    fs::write(seed_dir.join("hyb.bin"), &payload).unwrap();

    let torrent = create_torrent_bytes(
        &seed_dir.join("hyb.bin"),
        32 * 1024,
        TorrentFormat::Hybrid,
        false,
    )
    .unwrap();
    let parsed = parse_torrent_bytes(&torrent).unwrap();
    let v1 = parsed.infohash_v1.clone().expect("v1 hash");
    let v2 = parsed.infohash_v2.clone().expect("v2 hash");

    let (seeder, _) = open_loopback_manager(tmp.path(), "seeder_hyb");
    let mut seed_req = AddTorrentRequest::new(torrent, &seed_dir);
    seed_req.max_ratio = Some(10.0);
    let sid = seeder.add_torrent_bytes(seed_req).unwrap();
    wait_until(Duration::from_secs(15), "hybrid seeder ready", || {
        seeder.refresh_now();
        snap_of(&seeder, sid).filter(|s| s.ready_to_open)
    });

    // Part A: Magnet preview fetches metadata in isolated temp dir, preserves `&tr=`, no payload written.
    let (mgr_a, data_a) = open_loopback_manager(tmp.path(), "mgr_a");
    let magnet_v1_with_tr =
        format!("magnet:?xt=urn:btih:{v1}&dn=hyb.bin&tr=http%3A%2F%2F127.0.0.1%3A7777%2Fcustom");
    let pid = mgr_a.start_magnet_preview(&magnet_v1_with_tr).unwrap();
    mgr_a
        .connect_preview_peer(pid, "127.0.0.1", seeder.listen_port())
        .unwrap();

    let dl_a = tmp.path().join("dl_a");
    let preview = wait_until(
        Duration::from_secs(20),
        "magnet preview ready",
        || match mgr_a.poll_magnet_preview(pid, &dl_a).unwrap() {
            MagnetPreviewState::Ready(p) => Some(*p),
            MagnetPreviewState::Pending => None,
            other => panic!("unexpected preview state: {other:?}"),
        },
    );
    assert_eq!(preview.name, "hyb.bin");
    assert!(
        preview
            .trackers
            .iter()
            .any(|t| t == "http://127.0.0.1:7777/custom"),
        "magnet &tr= tracker must be preserved: {:?}",
        preview.trackers
    );
    assert!(!dl_a.join("hyb.bin").exists());
    // Preview temp folder was cleaned up after Ready.
    let leftover_previews: usize = fs::read_dir(data_a.join("previews"))
        .map(|it| it.count())
        .unwrap_or(0);
    assert_eq!(leftover_previews, 0);

    // Add from preview and verify extra tracker is attached + duplicate preview rejected for both v1 and v2.
    let mut add_req = AddTorrentRequest::new(preview.torrent_bytes, &dl_a);
    add_req.extra_trackers = preview.trackers;
    add_req.start_paused = true;
    let added_id = mgr_a.add_torrent_bytes(add_req).unwrap();
    mgr_a.select_torrent(Some(added_id));
    mgr_a.refresh_now();
    let details = mgr_a.selected_details().unwrap();
    assert!(
        details
            .trackers
            .iter()
            .any(|t| t.url == "http://127.0.0.1:7777/custom")
    );
    assert!(matches!(
        mgr_a.start_magnet_preview(format!("magnet:?xt=urn:btih:{v1}")),
        Err(TorrentError::Duplicate)
    ));
    assert!(matches!(
        mgr_a.start_magnet_preview(format!("magnet:?xt=urn:btmh:1220{v2}")),
        Err(TorrentError::Duplicate)
    ));
    mgr_a.shutdown(ShutdownMode::NormalQuit);

    // Part B: "Add now" magnet survives restart before metadata arrives AND pauses if files exist!
    let (mgr_b, data_b) = open_loopback_manager(tmp.path(), "mgr_b");
    let dl_b = tmp.path().join("dl_b");
    let mag_id = mgr_b
        .add_magnet_now(AddMagnetNowRequest::new(&magnet_v1_with_tr, &dl_b))
        .unwrap();
    mgr_b.refresh_now();
    let s_before = snap_of(&mgr_b, mag_id).unwrap();
    assert_eq!(s_before.state, TorrentState::FetchingMetadata);
    assert!(!s_before.has_metadata);
    mgr_b.shutdown(ShutdownMode::NormalQuit);

    // Pre-create an existing file at `dl_b/hyb.bin` before restarting so we verify auto-pause!
    fs::create_dir_all(&dl_b).unwrap();
    fs::write(dl_b.join("hyb.bin"), b"PRE_EXISTING_FILE").unwrap();

    let mgr_b2 = TorrentManager::new(TorrentManagerOptions::loopback(
        open_store(&data_b),
        data_b.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    mgr_b2.refresh_now();
    assert_eq!(
        snap_of(&mgr_b2, mag_id).unwrap().state,
        TorrentState::FetchingMetadata
    );
    mgr_b2
        .connect_peer(mag_id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    let after_meta = wait_until(
        Duration::from_secs(20),
        "add-now metadata + auto-pause",
        || {
            mgr_b2.refresh_now();
            snap_of(&mgr_b2, mag_id).filter(|s| s.has_metadata && s.state == TorrentState::Paused)
        },
    );
    assert_eq!(after_meta.stop_reason, StopReason::User);
    assert_eq!(
        fs::read(dl_b.join("hyb.bin")).unwrap(),
        b"PRE_EXISTING_FILE"
    );
    let notices = mgr_b2.take_notices();
    assert!(
        notices.iter().any(|n| n.message.contains("existing file")),
        "expected existing-file warning, got {notices:?}"
    );
    mgr_b2.shutdown(ShutdownMode::NormalQuit);

    // Part C: Hybrid post-metadata duplicate check (v1-only magnet + v2-only magnet).
    let (mgr_c, _) = open_loopback_manager(tmp.path(), "mgr_c");
    let dl_c = tmp.path().join("dl_c");
    let id_v1 = mgr_c
        .add_magnet_now(AddMagnetNowRequest::new(
            format!("magnet:?xt=urn:btih:{v1}"),
            &dl_c,
        ))
        .unwrap();
    let mut req_v2 = AddMagnetNowRequest::new(format!("magnet:?xt=urn:btmh:1220{v2}"), &dl_c);
    req_v2.start_paused = true;
    let id_v2 = mgr_c.add_magnet_now(req_v2).unwrap();
    assert_eq!(mgr_c.snapshot().len(), 2);

    mgr_c
        .connect_peer(id_v1, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(Duration::from_secs(20), "hybrid duplicate merged", || {
        mgr_c.refresh_now();
        let rows = mgr_c.snapshot();
        (rows.len() == 1 && rows[0].has_metadata).then_some(())
    });
    assert!(snap_of(&mgr_c, id_v2).is_none());
    let dup_notices = mgr_c.take_notices();
    assert!(
        dup_notices.iter().any(|n| n.message.contains("duplicate")),
        "expected duplicate notice, got {dup_notices:?}"
    );

    mgr_c.shutdown(ShutdownMode::NormalQuit);
    seeder.shutdown(ShutdownMode::NormalQuit);
}

#[test]
fn shared_space_reservations_corrupt_resume_and_quit_edge_cases() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let payload = pattern_bytes(256 * 1024, 111);
    fs::write(src_dir.join("item.bin"), &payload).unwrap();
    let torrent = create_torrent_bytes(
        &src_dir.join("item.bin"),
        32 * 1024,
        TorrentFormat::V1Only,
        false,
    )
    .unwrap();

    // 1. Shared SpaceReservations with HTTP DownloadId(1) vs TorrentId(1).
    let space = SpaceReservations::new();
    let dl_dir = tmp.path().join("space_dl");
    fs::create_dir_all(&dl_dir).unwrap();
    let http_guard = space
        .check_and_reserve_many(
            ReservationKey::Http(DownloadId(1)),
            &dl_dir,
            &[dl_dir.join("huge.ndpart")],
            u64::MAX / 2,
        )
        .unwrap_or_else(|_| {
            // Query available space by requesting something slightly below free space.
            let avail = match space.check_and_reserve_many(
                ReservationKey::Http(DownloadId(99)),
                &dl_dir,
                &[dl_dir.join("probe.ndpart")],
                u64::MAX,
            ) {
                Err(ndownloader_core::CoreError::NotEnoughSpace { available, .. }) => available,
                _ => 1024 * 1024,
            };
            space
                .check_and_reserve_many(
                    ReservationKey::Http(DownloadId(1)),
                    &dl_dir,
                    &[dl_dir.join("huge.ndpart")],
                    avail.saturating_sub(4096),
                )
                .expect("reserve nearly all free space")
        });

    let space_data = tmp.path().join("space_mgr");
    let mgr_space = TorrentManager::new(TorrentManagerOptions::loopback(
        open_store(&space_data),
        space_data.join("previews"),
        space.clone(),
    ))
    .unwrap();
    let err = mgr_space.add_torrent_bytes(AddTorrentRequest::new(torrent.clone(), &dl_dir));
    assert!(
        matches!(err, Err(TorrentError::NotEnoughSpace { .. })),
        "shared HTTP reservation must block torrent add, got {err:?}"
    );
    drop(http_guard);
    let tid = mgr_space
        .add_torrent_bytes(AddTorrentRequest::new(torrent.clone(), &dl_dir))
        .expect("torrent add succeeds once HTTP guard drops");
    assert_eq!(tid, TorrentId(1));

    // Quit right after adding at 0% (no files written yet) -> restart must NOT mark MissingFiles!
    mgr_space.shutdown(ShutdownMode::OsShutdown);
    let mgr_space2 = TorrentManager::new(TorrentManagerOptions::loopback(
        open_store(&space_data),
        space_data.join("previews"),
        space.clone(),
    ))
    .unwrap();
    let after_os_quit = wait_until(Duration::from_secs(10), "active after OsShutdown", || {
        mgr_space2.refresh_now();
        snap_of(&mgr_space2, tid).filter(|s| s.state != TorrentState::Checking)
    });
    assert_eq!(
        after_os_quit.stop_reason,
        StopReason::None,
        "OsShutdown must keep active torrent un-paused"
    );
    assert_ne!(
        after_os_quit.state,
        TorrentState::MissingFiles,
        "0% torrent quit right after add must not become MissingFiles"
    );
    mgr_space2.shutdown(ShutdownMode::NormalQuit);

    // 2. Corrupt `resume_data` in SQLite -> row is kept (never dropped) and Force Recheck recovers it!
    let (mgr_corrupt, corrupt_data) = open_loopback_manager(tmp.path(), "corrupt_mgr");
    let mut seed_req = AddTorrentRequest::new(torrent.clone(), &src_dir);
    seed_req.max_ratio = Some(10.0);
    let cid = mgr_corrupt.add_torrent_bytes(seed_req).unwrap();
    wait_until(Duration::from_secs(15), "corrupt test seeding", || {
        mgr_corrupt.refresh_now();
        snap_of(&mgr_corrupt, cid).filter(|s| s.ready_to_open)
    });
    mgr_corrupt.shutdown(ShutdownMode::NormalQuit);

    open_store(&corrupt_data)
        .save_resume_data(cid, b"NOT_VALID_BENCODE_CORRUPT")
        .unwrap();

    let mgr_corrupt2 = TorrentManager::new(TorrentManagerOptions::loopback(
        open_store(&corrupt_data),
        corrupt_data.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    mgr_corrupt2.refresh_now();
    let err_snap = snap_of(&mgr_corrupt2, cid).expect("corrupt resume must NEVER drop the row");
    assert_eq!(err_snap.state, TorrentState::Errored);
    assert!(
        err_snap
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Force Recheck"))
    );

    mgr_corrupt2.force_recheck(cid).unwrap();
    wait_until(Duration::from_secs(15), "rebuilt via Force Recheck", || {
        mgr_corrupt2.refresh_now();
        snap_of(&mgr_corrupt2, cid).filter(|s| {
            s.state == TorrentState::Seeding && s.ready_to_open && s.total_done == 256 * 1024
        })
    });
    mgr_corrupt2.shutdown(ShutdownMode::NormalQuit);

    // 3. Quit during an active magnet preview -> cleans temp dir, zero orphan rows!
    let (mgr_prev, prev_data) = open_loopback_manager(tmp.path(), "quit_preview");
    let parsed = parse_torrent_bytes(&torrent).unwrap();
    let _pid = mgr_prev
        .start_magnet_preview(format!(
            "magnet:?xt=urn:btih:{}",
            parsed.infohash_v1.unwrap()
        ))
        .unwrap();
    mgr_prev.shutdown(ShutdownMode::NormalQuit);
    let leftover: usize = fs::read_dir(prev_data.join("previews"))
        .map(|it| it.count())
        .unwrap_or(0);
    assert_eq!(leftover, 0);
    assert!(open_store(&prev_data).load_all().unwrap().is_empty());

    // 4. Quit immediately during a delete (`remove(id, true)` -> immediate `shutdown`) -> next start finishes delete!
    let quit_del_dir = tmp.path().join("quit_del_dir");
    fs::create_dir_all(&quit_del_dir).unwrap();
    let (seeder, _) = open_loopback_manager(tmp.path(), "seeder_qd");
    let mut sreq = AddTorrentRequest::new(torrent.clone(), &src_dir);
    sreq.max_ratio = Some(10.0);
    let sid = seeder.add_torrent_bytes(sreq).unwrap();
    wait_until(Duration::from_secs(15), "seeder_qd ready", || {
        seeder.refresh_now();
        snap_of(&seeder, sid).filter(|s| s.ready_to_open)
    });

    let (mgr_qd, qd_data) = open_loopback_manager(tmp.path(), "mgr_qd");
    let qid = mgr_qd
        .add_torrent_bytes(AddTorrentRequest::new(torrent, &quit_del_dir))
        .unwrap();
    mgr_qd
        .connect_peer(qid, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(Duration::from_secs(20), "qd downloaded", || {
        mgr_qd.refresh_now();
        snap_of(&mgr_qd, qid).filter(|s| s.ready_to_open)
    });
    assert!(quit_del_dir.join("item.bin").exists());
    mgr_qd.remove(qid, true).unwrap();
    mgr_qd.shutdown(ShutdownMode::NormalQuit);
    seeder.shutdown(ShutdownMode::NormalQuit);

    // Next startup guarantees cleanup finished and no row or file remains.
    let mgr_qd2 = TorrentManager::new(TorrentManagerOptions::loopback(
        open_store(&qd_data),
        qd_data.join("previews"),
        SpaceReservations::new(),
    ))
    .unwrap();
    assert!(mgr_qd2.snapshot().is_empty());
    assert!(!quit_del_dir.join("item.bin").exists());
    mgr_qd2.shutdown(ShutdownMode::NormalQuit);

    // 5. Corrupt/unreadable `torrents.sqlite` returns a clean error without panicking
    //    so the host app can display a sticky error banner and keep HTTP downloads working.
    let bad_db = tmp.path().join("corrupt_db").join("torrents.sqlite");
    fs::create_dir_all(bad_db.parent().unwrap()).unwrap();
    fs::write(&bad_db, b"definitely not a sqlite database file").unwrap();
    assert!(matches!(
        TorrentStore::open(&bad_db),
        Err(TorrentError::Storage(_))
    ));
}

#[test]
fn concurrent_multithreaded_add_pause_resume_remove_snapshot_never_deadlocks() {
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let runner = thread::spawn(move || {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        let mut torrents = Vec::new();
        for i in 0..8u8 {
            let p = src.join(format!("f_{i}.bin"));
            fs::write(&p, pattern_bytes(32 * 1024, 150 + i)).unwrap();
            let tb = create_torrent_bytes(&p, 16 * 1024, TorrentFormat::V1Only, false).unwrap();
            torrents.push(tb);
        }

        let (mgr, _) = open_loopback_manager(tmp.path(), "stress");
        let dl_dir = tmp.path().join("dl");
        let deadline = Instant::now() + Duration::from_millis(1200);

        let mut threads = Vec::new();
        for t_idx in 0..4usize {
            let m = mgr.clone();
            let dir = dl_dir.clone();
            let t_a = torrents[t_idx * 2].clone();
            let t_b = torrents[t_idx * 2 + 1].clone();
            threads.push(thread::spawn(move || {
                let mut iter = 0u32;
                while Instant::now() < deadline {
                    let bytes = if iter.is_multiple_of(2) { &t_a } else { &t_b };
                    let mut req = AddTorrentRequest::new(bytes.clone(), &dir);
                    req.start_paused = iter.is_multiple_of(3);
                    if let Ok(id) = m.add_torrent_bytes(req) {
                        m.select_torrent(Some(id));
                        let _ = m.snapshot();
                        let _ = m.selected_details();
                        let _ = m.pause(id);
                        let _ = m.resume(id);
                        if iter.is_multiple_of(4) {
                            let _ = m.pause_all();
                            let _ = m.resume_all();
                        }
                        let _ = m.remove(id, !iter.is_multiple_of(2));
                    }
                    let _ = m.take_notices();
                    iter = iter.wrapping_add(1);
                }
            }));
        }

        for th in threads {
            th.join().expect("worker thread panicked");
        }
        mgr.shutdown(ShutdownMode::NormalQuit);
        let _ = done_tx.send(());
    });

    match done_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(()) => runner.join().expect("stress runner panicked"),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            // Propagate real panic instead of misreporting as deadlock.
            runner.join().expect("stress runner panicked");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("concurrent TorrentManager stress test deadlocked (exceeded 30s)");
        }
    }
}
