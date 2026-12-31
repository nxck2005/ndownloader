//! Real-`libtorrent` loopback spike tests for Phase 2 Milestone 0.
//!
//! Every test runs strictly on `127.0.0.1` with DHT, LSD, UPnP, and NAT-PMP off.

use ndownloader_torrent::{
    AddTorrentOptions, AlertKind, DiskIoMode, SessionConfig, TorrentAlert, TorrentFormat,
    TorrentSession, create_torrent_bytes, resume_flags,
};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

fn deterministic_payload(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(17)).wrapping_add(i / 251)) as u8)
        .collect()
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cond()
}

fn wait_for_alert(
    ses: &mut TorrentSession,
    timeout: Duration,
    mut pred: impl FnMut(&TorrentAlert) -> bool,
) -> Option<TorrentAlert> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for alert in ses.pop_alerts() {
            if pred(&alert) {
                return Some(alert);
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    None
}

fn wait_for_seed_ready(ses: &mut TorrentSession, id: i64) {
    let ok = wait_until(Duration::from_secs(10), || {
        let _ = ses.pop_alerts();
        ses.status(id)
            .is_ok_and(|s| s.is_seeding && s.total_done == s.total_wanted && s.total_wanted > 0)
    });
    assert!(ok, "seeder never became ready: {:?}", ses.status(id));
}

#[test]
fn loopback_multi_file_transfer_is_byte_exact_and_partfile_uses_get_best() {
    let seed_dir = tempfile::tempdir().unwrap();
    let pack = seed_dir.path().join("pack");
    fs::create_dir_all(pack.join("sub")).unwrap();
    let file_a = deterministic_payload(192 * 1024);
    let file_b = deterministic_payload(111 * 1024);
    fs::write(pack.join("a.bin"), &file_a).unwrap();
    fs::write(pack.join("sub").join("b.bin"), &file_b).unwrap();

    let torrent = create_torrent_bytes(&pack, 32 * 1024, TorrentFormat::Hybrid, false).unwrap();

    let mut seeder = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let seed_id = seeder
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent.clone(),
            seed_dir.path(),
        ))
        .unwrap();
    wait_for_seed_ready(&mut seeder, seed_id);
    let seed_port = seeder.listen_port();
    assert_ne!(seed_port, 0);

    let leech_dir = tempfile::tempdir().unwrap();
    let mut leecher = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let leech_id = leecher
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent,
            leech_dir.path(),
        ))
        .unwrap();
    leecher
        .connect_peer(leech_id, "127.0.0.1", seed_port)
        .unwrap();

    let done = wait_until(Duration::from_secs(15), || {
        let _ = seeder.pop_alerts();
        let _ = leecher.pop_alerts();
        leecher.status(leech_id).is_ok_and(|s| s.is_finished)
    });
    assert!(
        done,
        "leecher did not finish: {:?}",
        leecher.status(leech_id)
    );

    // `all_time_download` updates on libtorrent's 1-second `second_tick()`.
    // Hybrid multi-file torrents may transfer v1 padding bytes in addition to
    // file payload bytes, so `all_time_download >= expected_total`.
    let expected_total = (file_a.len() + file_b.len()) as i64;
    assert!(
        wait_until(Duration::from_secs(3), || {
            let _ = leecher.pop_alerts();
            leecher
                .status(leech_id)
                .is_ok_and(|s| s.all_time_download >= expected_total)
        }),
        "all_time_download did not settle: {:?}",
        leecher.status(leech_id)
    );
    let st = leecher.status(leech_id).unwrap();
    assert_eq!(st.infohash_v1.len(), 40);
    assert_eq!(st.infohash_v2.len(), 64);
    // Hybrid torrents use the truncated 20-byte (40 hex char) v2 hash for `.parts`.
    assert_eq!(
        st.partfile_name,
        format!(".{}.parts", &st.infohash_v2[..40])
    );
    assert!(st.all_time_download >= expected_total);

    drop(leecher);
    drop(seeder);

    assert_eq!(
        fs::read(leech_dir.path().join("pack").join("a.bin")).unwrap(),
        file_a
    );
    assert_eq!(
        fs::read(leech_dir.path().join("pack").join("sub").join("b.bin")).unwrap(),
        file_b
    );
}

#[test]
fn peer_class_filter_throttles_loopback_connections() {
    let seed_dir = tempfile::tempdir().unwrap();
    let payload = deterministic_payload(512 * 1024);
    let seed_file = seed_dir.path().join("capped.bin");
    fs::write(&seed_file, &payload).unwrap();

    let torrent =
        create_torrent_bytes(&seed_file, 32 * 1024, TorrentFormat::V1Only, false).unwrap();

    let mut seeder = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let seed_id = seeder
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent.clone(),
            seed_dir.path(),
        ))
        .unwrap();
    wait_for_seed_ready(&mut seeder, seed_id);
    let seed_port = seeder.listen_port();

    let leech_dir = tempfile::tempdir().unwrap();
    let mut cfg = SessionConfig::loopback(DiskIoMode::Pread);
    cfg.download_rate_limit = 256 * 1024; // 256 KiB/s -> 512 KiB takes ~2s
    cfg.apply_rate_limits_to_local_network = true;
    let mut leecher = TorrentSession::new(&cfg).unwrap();
    let leech_id = leecher
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent,
            leech_dir.path(),
        ))
        .unwrap();

    let start = Instant::now();
    leecher
        .connect_peer(leech_id, "127.0.0.1", seed_port)
        .unwrap();
    let done = wait_until(Duration::from_secs(15), || {
        let _ = seeder.pop_alerts();
        let _ = leecher.pop_alerts();
        leecher.status(leech_id).is_ok_and(|s| s.is_finished)
    });
    let elapsed = start.elapsed();
    assert!(done, "throttled loopback transfer did not finish");
    assert!(
        elapsed >= Duration::from_millis(1200),
        "loopback download finished too fast ({elapsed:?}), peer class filter did not cap local traffic"
    );
    drop(leecher);
    drop(seeder);
    assert_eq!(
        fs::read(leech_dir.path().join("capped.bin")).unwrap(),
        payload
    );
}

#[test]
fn upload_mode_preview_fetches_magnet_metadata_without_writing_payload() {
    let seed_dir = tempfile::tempdir().unwrap();
    let payload = deterministic_payload(256 * 1024);
    let seed_file = seed_dir.path().join("preview.bin");
    fs::write(&seed_file, &payload).unwrap();

    let torrent =
        create_torrent_bytes(&seed_file, 32 * 1024, TorrentFormat::V1Only, false).unwrap();

    let mut seeder = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let seed_id = seeder
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent,
            seed_dir.path(),
        ))
        .unwrap();
    wait_for_seed_ready(&mut seeder, seed_id);
    let seed_st = seeder.status(seed_id).unwrap();
    let seed_port = seeder.listen_port();
    assert_eq!(
        seed_st.partfile_name,
        format!(".{}.parts", seed_st.infohash_v1)
    );

    let preview_dir = tempfile::tempdir().unwrap();
    let mut leecher = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let mut opts = AddTorrentOptions::from_magnet(
        format!("magnet:?xt=urn:btih:{}", seed_st.infohash_v1),
        preview_dir.path(),
    );
    opts.upload_mode = true;
    let preview_id = leecher.add_torrent(&opts).unwrap();
    let initial = leecher.status(preview_id).unwrap();
    assert!(!initial.is_auto_managed);
    assert!(!initial.is_paused);

    leecher
        .connect_peer(preview_id, "127.0.0.1", seed_port)
        .unwrap();
    let alert = wait_for_alert(&mut leecher, Duration::from_secs(10), |a| {
        a.kind == AlertKind::MetadataReceived && a.torrent_id == preview_id
    })
    .expect("never received magnet metadata in upload_mode");
    assert!(!alert.payload.is_empty());
    assert!(
        !preview_dir.path().join("preview.bin").exists(),
        "upload_mode preview must never write payload files"
    );
}

#[test]
fn fast_resume_stop_when_ready_idle_skip_move_fail_if_exist_and_safe_remove() {
    let seed_dir = tempfile::tempdir().unwrap();
    let payload = deterministic_payload(256 * 1024);
    let seed_file = seed_dir.path().join("resume.bin");
    fs::write(&seed_file, &payload).unwrap();
    let torrent =
        create_torrent_bytes(&seed_file, 32 * 1024, TorrentFormat::V1Only, false).unwrap();

    let mut seeder = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let seed_id = seeder
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent.clone(),
            seed_dir.path(),
        ))
        .unwrap();
    wait_for_seed_ready(&mut seeder, seed_id);
    let seed_port = seeder.listen_port();

    let leech_dir = tempfile::tempdir().unwrap();
    let resume_blob = {
        let mut leecher = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
        let id = leecher
            .add_torrent(&AddTorrentOptions::from_torrent_bytes(
                torrent.clone(),
                leech_dir.path(),
            ))
            .unwrap();
        leecher.connect_peer(id, "127.0.0.1", seed_port).unwrap();
        assert!(wait_until(Duration::from_secs(15), || {
            let _ = seeder.pop_alerts();
            let _ = leecher.pop_alerts();
            leecher
                .status(id)
                .is_ok_and(|s| s.is_finished && s.all_time_download == payload.len() as i64)
        }));

        // First save unconditionally (flush cache, never save_info_dict).
        leecher
            .save_resume_data(id, resume_flags::FLUSH_DISK_CACHE)
            .unwrap();
        let saved = wait_for_alert(&mut leecher, Duration::from_secs(5), |a| {
            a.kind == AlertKind::SaveResumeData && a.torrent_id == id
        })
        .expect("missing SaveResumeData alert");
        assert!(!saved.payload.is_empty());

        // Second periodic save without IF_COUNTERS_CHANGED must report NotModified on an idle torrent.
        std::thread::sleep(Duration::from_millis(1200));
        leecher
            .save_resume_data(id, resume_flags::PERIODIC_MODIFIED)
            .unwrap();
        let skipped = wait_for_alert(&mut leecher, Duration::from_secs(5), |a| {
            a.torrent_id == id
                && matches!(
                    a.kind,
                    AlertKind::SaveResumeData | AlertKind::SaveResumeDataFailed
                )
        })
        .expect("missing periodic save response");
        assert_eq!(skipped.kind, AlertKind::SaveResumeDataFailed);
        assert!(
            skipped.is_not_modified,
            "idle seeding torrent should skip periodic save with resume_data_not_modified, got: {:?}",
            skipped
        );

        leecher.pause_session();
        saved.payload
    };

    // Restart a fresh session with stop_when_ready + saved resume_data:
    // must resume with 0 extra downloaded bytes and pause itself once ready.
    let mut restarted = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let mut opts = AddTorrentOptions::from_torrent_bytes(torrent, leech_dir.path());
    opts.resume_data = resume_blob;
    opts.stop_when_ready = true;
    let id = restarted.add_torrent(&opts).unwrap();

    let paused_ready = wait_until(Duration::from_secs(10), || {
        let _ = restarted.pop_alerts();
        restarted
            .status(id)
            .is_ok_and(|s| s.is_paused && s.total_done == payload.len() as i64)
    });
    assert!(
        paused_ready,
        "stop_when_ready did not settle paused with saved progress: {:?}",
        restarted.status(id)
    );
    let st = restarted.status(id).unwrap();
    assert_eq!(st.all_time_download, payload.len() as i64);

    // move_storage(fail_if_exist) must refuse to overwrite an existing destination file.
    let clash_dir = tempfile::tempdir().unwrap();
    let clash_file = clash_dir.path().join("resume.bin");
    fs::write(&clash_file, b"user-owned file").unwrap();
    restarted.move_storage(id, clash_dir.path()).unwrap();
    let move_alert = wait_for_alert(&mut restarted, Duration::from_secs(5), |a| {
        a.torrent_id == id
            && matches!(
                a.kind,
                AlertKind::StorageMoved | AlertKind::StorageMovedFailed
            )
    })
    .expect("missing storage move alert");
    assert_eq!(move_alert.kind, AlertKind::StorageMovedFailed);
    assert_eq!(fs::read(&clash_file).unwrap(), b"user-owned file");

    // remove_torrent(delete_partfile = true) must emit TorrentDeleted / empty-error
    // TorrentDeleteFailed and leave payload files intact for Rust's safe delete.
    restarted.remove_torrent(id, true).unwrap();
    let del_alert = wait_for_alert(&mut restarted, Duration::from_secs(5), |a| {
        a.torrent_id == id
            && matches!(
                a.kind,
                AlertKind::TorrentDeleted | AlertKind::TorrentDeleteFailed
            )
    })
    .expect("missing torrent delete alert");
    if del_alert.kind == AlertKind::TorrentDeleteFailed {
        assert_eq!(
            del_alert.error_code, 0,
            "unexpected delete_partfile error: {:?}",
            del_alert
        );
    }
    assert!(
        leech_dir.path().join("resume.bin").exists(),
        "remove_torrent(delete_partfile) must never delete user/payload files"
    );
}

#[test]
fn private_torrent_and_paused_force_recheck_keep_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let payload = deterministic_payload(256 * 1024);
    let file_path = dir.path().join("private.bin");
    fs::write(&file_path, &payload).unwrap();

    let torrent = create_torrent_bytes(&file_path, 32 * 1024, TorrentFormat::V1Only, true).unwrap();

    let mut ses = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let mut opts = AddTorrentOptions::from_torrent_bytes(torrent, dir.path());
    opts.paused = true;
    opts.disable_pex = true;
    let id = ses.add_torrent(&opts).unwrap();

    let st = ses.status(id).unwrap();
    assert!(st.is_private);
    assert!(st.is_paused);
    assert!(!st.is_auto_managed);
    assert!(st.pex_disabled);

    // Paused force_recheck calls force_recheck() first, then sets
    // stop_when_ready + auto_managed so it checks and returns to paused.
    ses.force_recheck(id, true).unwrap();
    let checked = wait_for_alert(&mut ses, Duration::from_secs(10), |a| {
        a.kind == AlertKind::TorrentChecked && a.torrent_id == id
    });
    assert!(checked.is_some(), "paused force_recheck did not complete");

    let settled = wait_until(Duration::from_secs(5), || {
        let _ = ses.pop_alerts();
        ses.status(id).is_ok_and(|s| {
            s.is_paused && !s.is_auto_managed && s.total_done == payload.len() as i64
        })
    });
    assert!(
        settled,
        "paused force_recheck did not return to stopped with full progress: {:?}",
        ses.status(id)
    );
}

#[test]
fn large_hybrid_torrent_resume_size_save_and_load_measurement() {
    let mb: usize = std::env::var("M0_HYBRID_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64);
    let total_bytes = mb * 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("hybrid_large.bin");

    // Write deterministic non-zero blocks so v2 Merkle trees are fully populated.
    let block = deterministic_payload(1024 * 1024);
    {
        use std::io::Write;
        let mut f = fs::File::create(&file_path).unwrap();
        for _ in 0..mb {
            f.write_all(&block).unwrap();
        }
        f.sync_all().unwrap();
    }

    let torrent =
        create_torrent_bytes(&file_path, 256 * 1024, TorrentFormat::Hybrid, false).unwrap();

    let mut ses = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let id = ses
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent.clone(),
            dir.path(),
        ))
        .unwrap();
    wait_for_seed_ready(&mut ses, id);

    let save_start = Instant::now();
    ses.save_resume_data(id, resume_flags::FLUSH_DISK_CACHE)
        .unwrap();
    let saved = wait_for_alert(&mut ses, Duration::from_secs(15), |a| {
        a.kind == AlertKind::SaveResumeData && a.torrent_id == id
    })
    .expect("hybrid save_resume_data timed out");
    let save_ms = save_start.elapsed().as_secs_f64() * 1000.0;
    drop(ses);

    let load_start = Instant::now();
    let mut ses2 = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let mut opts = AddTorrentOptions::from_torrent_bytes(torrent.clone(), dir.path());
    opts.resume_data = saved.payload.clone();
    opts.stop_when_ready = true;
    let id2 = ses2.add_torrent(&opts).unwrap();
    assert!(wait_until(Duration::from_secs(15), || {
        let _ = ses2.pop_alerts();
        ses2.status(id2)
            .is_ok_and(|s| s.is_paused && s.total_done == total_bytes as i64)
    }));
    let load_ms = load_start.elapsed().as_secs_f64() * 1000.0;

    let gib = total_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let mib_per_gib = (saved.payload.len() as f64 / (1024.0 * 1024.0)) / gib;
    println!(
        "[M0 hybrid] content={mb} MiB torrent_meta={} bytes resume_data={} bytes ({mib_per_gib:.2} MiB/GiB) save={save_ms:.1} ms load={load_ms:.1} ms",
        torrent.len(),
        saved.payload.len()
    );
    assert!(Path::new(&file_path).exists());
    assert!(!saved.payload.is_empty());
}

/// Inserts a top-level `url-list` bencode entry into a `.torrent` dictionary
/// produced by `create_torrent_bytes` (`"url-list"` sorts after all keys emitted
/// by `lt::create_torrent::generate()`).
fn append_url_seed(mut torrent_bytes: Vec<u8>, url: &str) -> Vec<u8> {
    assert_eq!(torrent_bytes.pop(), Some(b'e'));
    torrent_bytes.extend_from_slice(format!("8:url-list{}:{url}e", url.len()).as_bytes());
    torrent_bytes
}

#[test]
fn web_seed_only_torrent_downloads_from_local_http_server() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let seed_dir = tempfile::tempdir().unwrap();
    let payload = deterministic_payload(512 * 1024);
    let seed_file = seed_dir.path().join("webseed.bin");
    fs::write(&seed_file, &payload).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let body = Arc::new(payload.clone());

    let srv_thread = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let body = Arc::clone(&body);
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let range = req.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("range")
                        .then(|| v.trim().strip_prefix("bytes="))?
                });
                let (start, end) = match range.and_then(|r| r.split_once('-')) {
                    Some((a, b)) => {
                        let s: usize = a.parse().unwrap_or(0);
                        let e: usize = b.parse().unwrap_or(body.len() - 1).min(body.len() - 1);
                        (s, e)
                    }
                    None => (0, body.len() - 1),
                };
                let slice = &body[start..=end];
                let header = if range.is_some() {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        slice.len(),
                        start,
                        end,
                        body.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    )
                };
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
            });
        }
    });

    let base_torrent =
        create_torrent_bytes(&seed_file, 32 * 1024, TorrentFormat::V1Only, false).unwrap();
    let torrent = append_url_seed(
        base_torrent,
        &format!("http://127.0.0.1:{port}/webseed.bin"),
    );

    let leech_dir = tempfile::tempdir().unwrap();
    let mut leecher = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let id = leecher
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent,
            leech_dir.path(),
        ))
        .unwrap();

    // No BitTorrent peers connected — must finish strictly via the HTTP web seed.
    let done = wait_for_alert(&mut leecher, Duration::from_secs(15), |a| {
        a.torrent_id == id && a.kind == AlertKind::TorrentFinished
    });
    assert!(
        done.is_some(),
        "web-seed-only torrent did not finish: {:?}",
        leecher.status(id)
    );
    // Drop the session so libtorrent's async disk I/O threads flush every
    // remaining write to disk before we verify bytes.
    drop(leecher);
    stop.store(true, Ordering::Relaxed);
    let _ = srv_thread.join();

    assert_eq!(
        fs::read(leech_dir.path().join("webseed.bin")).unwrap(),
        payload
    );
}

#[test]
fn v2_only_torrent_with_one_bad_piece_keeps_remaining_good_pieces() {
    let dir = tempfile::tempdir().unwrap();
    let piece_size = 32 * 1024;
    let payload = deterministic_payload(16 * piece_size);
    let file_path = dir.path().join("v2check.bin");
    fs::write(&file_path, &payload).unwrap();

    let torrent =
        create_torrent_bytes(&file_path, piece_size as i32, TorrentFormat::V2Only, false).unwrap();

    // Flip one byte in piece 5 so 15 of 16 pieces remain valid on disk.
    let mut corrupted = payload;
    corrupted[5 * piece_size + 100] ^= 0xff;
    fs::write(&file_path, &corrupted).unwrap();

    let mut ses = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let mut opts = AddTorrentOptions::from_torrent_bytes(torrent, dir.path());
    opts.stop_when_ready = true;
    let id = ses.add_torrent(&opts).unwrap();

    let checked = wait_for_alert(&mut ses, Duration::from_secs(10), |a| {
        a.kind == AlertKind::TorrentChecked && a.torrent_id == id
    });
    assert!(checked.is_some(), "v2 torrent never finished checking");

    let st = ses.status(id).unwrap();
    assert_eq!(
        st.num_pieces, 15,
        "v2 piece layers should verify 15 of 16 good pieces, got {:?}",
        st
    );
    assert_eq!(st.total_done, (15 * piece_size) as i64);
}

#[test]
fn adding_duplicate_torrent_errors_without_affecting_original() {
    let dir = tempfile::tempdir().unwrap();
    let payload = deterministic_payload(64 * 1024);
    let file_path = dir.path().join("dup.bin");
    fs::write(&file_path, &payload).unwrap();

    let torrent =
        create_torrent_bytes(&file_path, 32 * 1024, TorrentFormat::V1Only, false).unwrap();

    let mut ses = TorrentSession::new(&SessionConfig::loopback(DiskIoMode::Pread)).unwrap();
    let id1 = ses
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent.clone(),
            dir.path(),
        ))
        .unwrap();
    let dup = ses.add_torrent(&AddTorrentOptions::from_torrent_bytes(torrent, dir.path()));
    assert!(
        dup.is_err(),
        "adding the same torrent twice must return an error, got {dup:?}"
    );

    let st = ses.status(id1).unwrap();
    assert_eq!(st.total_wanted, payload.len() as i64);
    assert_eq!(st.infohash_v1.len(), 40);
}
