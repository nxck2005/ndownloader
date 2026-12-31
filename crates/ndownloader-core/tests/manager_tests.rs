mod common;

use common::{FakeServer, InflightCounter, ServerKnob, payload};
use ndownloader_core::filename::part_path;
use ndownloader_core::manager::{AddOptions, Manager, ManagerOptions};
use ndownloader_core::store::Store;
use ndownloader_core::{CoreError, DownloadId, DownloadState, RequestSpec};
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn add_opts(url: String, dir: &std::path::Path) -> AddOptions {
    let mut opts = AddOptions::new(RequestSpec::new(url), dir.to_path_buf());
    opts.threads = Some(4);
    opts.chunk_size_override = Some(64 * 1024);
    opts
}

async fn wait_for_state(m: &Manager, id: DownloadId, pred: impl Fn(&DownloadState) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(row) = m.snapshot().into_iter().find(|r| r.id == id)
            && pred(&row.state)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("download {id:?} did not reach expected state");
}

async fn wait_for_bytes(m: &Manager, id: DownloadId) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(row) = m.snapshot().into_iter().find(|r| r.id == id)
            && row.output_path.is_some()
            && row.progress.done > 0
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("download {id:?} never started transferring bytes");
}

async fn wait_for_completed_chunk(m: &Manager, id: DownloadId) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(row) = m.snapshot().into_iter().find(|r| r.id == id)
            && !row.progress.completed_chunks.is_empty()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let row = m.snapshot().into_iter().find(|r| r.id == id);
    panic!("download {id:?} never flushed a completed chunk: {row:?}");
}

#[tokio::test]
async fn manager_shares_one_limiter_and_enforces_max_active() {
    let data = payload(512 * 1024);
    let shared = InflightCounter::new();

    let mut k1 = ServerKnob::ranged(data.clone());
    k1.delay = Duration::from_millis(10);
    k1.shared_inflight = Some(Arc::clone(&shared));
    let s1 = FakeServer::start_http(k1).await;

    let mut k2 = ServerKnob::ranged(data.clone());
    k2.delay = Duration::from_millis(10);
    k2.shared_inflight = Some(Arc::clone(&shared));
    let s2 = FakeServer::start_http(k2).await;

    let mut opts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    opts.max_active = 2;
    opts.max_conns = 3;
    opts.per_host = 8;
    let m = Manager::new(opts).unwrap();

    let dir = tempfile::tempdir().unwrap();
    for i in 0..4 {
        let srv = if i % 2 == 0 { &s1 } else { &s2 };
        m.add(add_opts(srv.url(&format!("/f{i}.bin")), dir.path()))
            .unwrap();
    }

    let cancel = CancellationToken::new();
    let m_poll = m.clone();
    let poll_stop = CancellationToken::new();
    let poll_stop_bg = poll_stop.clone();
    let peak_task = tokio::spawn(async move {
        let mut peak = 0usize;
        while !poll_stop_bg.is_cancelled() {
            let active = m_poll
                .snapshot()
                .into_iter()
                .filter(|r| r.state == DownloadState::Running)
                .count();
            peak = peak.max(active);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        peak
    });

    m.start(cancel.clone());
    m.wait().await.unwrap();
    poll_stop.cancel();
    let peak_active = peak_task.await.unwrap();
    cancel.cancel();

    assert!(peak_active <= 2, "peak active {peak_active} > 2");
    assert!(shared.peak() <= 3, "global inflight {} > 3", shared.peak());
    for row in m.snapshot() {
        assert_eq!(row.state, DownloadState::Done);
        assert_eq!(fs::read(row.output_path.unwrap()).unwrap(), data);
    }
}

#[tokio::test]
async fn manager_pause_frees_slot_cancel_and_retry_work_and_done_retry_forks() {
    let data = payload(1024 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(30);
    let srv = FakeServer::start_http(knob).await;

    let mut opts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    opts.max_active = 1;
    let m = Manager::new(opts).unwrap();
    let dir = tempfile::tempdir().unwrap();

    let first = m.add(add_opts(srv.url("/first.bin"), dir.path())).unwrap();
    let second = m.add(add_opts(srv.url("/second.bin"), dir.path())).unwrap();

    let cancel = CancellationToken::new();
    m.start(cancel.clone());

    wait_for_bytes(&m, first).await;
    m.pause(first).unwrap();
    wait_for_state(&m, first, |s| *s == DownloadState::Paused).await;

    // Second must acquire the freed slot and complete while first stays paused.
    srv.state.lock().unwrap().delay = Duration::ZERO;
    wait_for_state(&m, second, |s| *s == DownloadState::Done).await;

    // Resume first and verify byte-exact completion.
    m.resume(first).unwrap();
    wait_for_state(&m, first, |s| *s == DownloadState::Done).await;
    m.wait().await.unwrap();

    let second_path = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == second)
        .unwrap()
        .output_path
        .unwrap();
    assert_eq!(fs::read(&second_path).unwrap(), data);

    // Retrying a Done download forks into "second (1).bin" without touching original.
    m.retry(second).unwrap();
    wait_for_state(&m, second, |s| *s == DownloadState::Done).await;
    let forked_path = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == second)
        .unwrap()
        .output_path
        .unwrap();
    assert_ne!(forked_path, second_path);
    assert_eq!(forked_path, dir.path().join("second (1).bin"));
    assert_eq!(fs::read(&second_path).unwrap(), data);
    assert_eq!(fs::read(&forked_path).unwrap(), data);

    // Cancel a running download, then retry it to completion (no sticky cancel).
    srv.state.lock().unwrap().delay = Duration::from_millis(30);
    let third = m.add(add_opts(srv.url("/third.bin"), dir.path())).unwrap();
    wait_for_bytes(&m, third).await;
    let third_part = dir.path().join("third.bin.ndpart");
    assert!(third_part.exists());
    m.cancel(third).unwrap();
    wait_for_state(&m, third, |s| *s == DownloadState::Canceled).await;
    assert!(!third_part.exists(), "cancel left the unfinished file");

    srv.state.lock().unwrap().delay = Duration::ZERO;
    m.retry(third).unwrap();
    wait_for_state(&m, third, |s| *s == DownloadState::Done).await;
    let third_path = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == third)
        .unwrap()
        .output_path
        .unwrap();
    assert_eq!(fs::read(third_path).unwrap(), data);

    cancel.cancel();
}

#[tokio::test]
async fn manager_continues_after_failure_removes_files_and_rejects_unknown_id() {
    let data = payload(256 * 1024);
    let srv = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;

    let mut opts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    opts.max_active = 1;
    opts.max_retries = 0;
    let m = Manager::new(opts).unwrap();
    let dir = tempfile::tempdir().unwrap();

    let bad = m
        .add(add_opts("http://127.0.0.1:1/nope.bin".into(), dir.path()))
        .unwrap();
    let good = m.add(add_opts(srv.url("/good.bin"), dir.path())).unwrap();

    let cancel = CancellationToken::new();
    m.start(cancel.clone());
    assert!(m.wait().await.is_err());

    let snaps = m.snapshot();
    let bad_row = snaps.iter().find(|r| r.id == bad).unwrap();
    let good_row = snaps.iter().find(|r| r.id == good).unwrap();
    assert!(matches!(bad_row.state, DownloadState::Failed { .. }));
    assert_eq!(good_row.state, DownloadState::Done);
    let good_path = good_row.output_path.clone().unwrap();
    assert_eq!(fs::read(&good_path).unwrap(), data);

    // Remove deletes DB row and file on disk.
    m.remove(good, true).unwrap();
    assert!(!good_path.exists());
    assert!(m.snapshot().iter().all(|r| r.id != good));

    // Unknown ID errors cleanly across controls.
    let bogus = DownloadId(9999);
    assert!(matches!(m.pause(bogus), Err(CoreError::NoSuchDownload(_))));
    assert!(matches!(m.resume(bogus), Err(CoreError::NoSuchDownload(_))));
    assert!(matches!(m.retry(bogus), Err(CoreError::NoSuchDownload(_))));
    assert!(matches!(m.cancel(bogus), Err(CoreError::NoSuchDownload(_))));
    assert!(matches!(
        m.remove(bogus, false),
        Err(CoreError::NoSuchDownload(_))
    ));

    cancel.cancel();
}

#[tokio::test]
async fn sqlite_restart_recovers_and_resumes_in_progress_download() {
    let data = payload(1024 * 1024); // 16 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(25);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ndownloader.sqlite");

    let id;
    let partial_final;
    {
        let store = Store::open(&db_path).unwrap();
        let m1 = Manager::new(ManagerOptions::with_store(store)).unwrap();
        id = m1
            .add(add_opts(srv.url("/survive.bin"), dir.path()))
            .unwrap();
        let cancel1 = CancellationToken::new();
        m1.start(cancel1.clone());

        wait_for_completed_chunk(&m1, id).await;
        m1.pause(id).unwrap();
        wait_for_state(&m1, id, |s| *s == DownloadState::Paused).await;

        let snap = m1.snapshot().into_iter().find(|r| r.id == id).unwrap();
        partial_final = snap.output_path.unwrap();
        assert!(part_path(&partial_final).exists());
        assert!(!partial_final.exists());

        cancel1.cancel();
        m1.wait().await.unwrap_or(());
    }

    // Reopen a brand new Manager on the same SQLite DB and resume.
    {
        let mut st = srv.state.lock().unwrap();
        st.delay = Duration::ZERO;
        st.served = 0;
    }
    let store2 = Store::open(&db_path).unwrap();
    let m2 = Manager::new(ManagerOptions::with_store(store2)).unwrap();
    let restored = m2.snapshot().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(restored.state, DownloadState::Paused);
    assert!(restored.progress.done > 0);
    assert_eq!(restored.progress.chunk_count, 16);
    assert!(!restored.progress.completed_chunks.is_empty());

    let cancel2 = CancellationToken::new();
    m2.start(cancel2.clone());
    m2.resume(id).unwrap();
    m2.wait().await.unwrap();
    cancel2.cancel();

    let final_snap = m2.snapshot().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(final_snap.state, DownloadState::Done);
    assert_eq!(final_snap.output_path.unwrap(), partial_final);
    assert!(!part_path(&partial_final).exists());
    assert_eq!(fs::read(&partial_final).unwrap(), data);
    assert!(
        srv.state.lock().unwrap().served < 17,
        "restarted manager refetched already completed chunks"
    );

    // Live per-download speed limit persists across restarts and global cap updates live.
    m2.set_global_speed_limit_bps(200_000);
    assert_eq!(m2.global_speed_limit_bps(), 200_000);
    m2.set_download_speed_limit_bps(id, 123_456).unwrap();
    let store3 = Store::open(&db_path).unwrap();
    let m3 = Manager::new(ManagerOptions::with_store(store3)).unwrap();
    let reloaded = m3.snapshot().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(reloaded.speed_limit_bps, 123_456);
}

#[tokio::test]
async fn active_ms_ticks_live_and_persists_across_restart() {
    let data = payload(2 * 1024 * 1024);
    let mut knob = ServerKnob::ranged(data);
    knob.delay = Duration::from_millis(25);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("ndownloader.sqlite");

    let id;
    let saved_active_ms;
    {
        let store = Store::open(&db_path).unwrap();
        let m1 = Manager::new(ManagerOptions::with_store(store)).unwrap();
        id = m1
            .add(add_opts(srv.url("/active.bin"), dir.path()))
            .unwrap();
        let cancel1 = CancellationToken::new();
        m1.start(cancel1.clone());

        wait_for_completed_chunk(&m1, id).await;
        let live = m1.snapshot().into_iter().find(|r| r.id == id).unwrap();
        assert!(live.active_ms > 0, "active_ms should tick while running");

        m1.pause(id).unwrap();
        wait_for_state(&m1, id, |s| *s == DownloadState::Paused).await;
        let paused = m1.snapshot().into_iter().find(|r| r.id == id).unwrap();
        saved_active_ms = paused.active_ms;
        assert!(saved_active_ms > 0);

        cancel1.cancel();
        m1.wait().await.unwrap_or(());
    }

    let store2 = Store::open(&db_path).unwrap();
    let m2 = Manager::new(ManagerOptions::with_store(store2)).unwrap();
    let restored = m2.snapshot().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(restored.state, DownloadState::Paused);
    assert_eq!(restored.active_ms, saved_active_ms);
}

#[tokio::test]
async fn remove_running_from_outside_tokio_cleans_only_its_own_files_without_clobbering_user_file()
{
    let data = payload(512 * 1024);
    let mut doomed_knob = ServerKnob::ranged(data.clone());
    doomed_knob.delay = Duration::from_millis(80);
    let srv_doomed = FakeServer::start_http(doomed_knob).await;

    let mut slow_knob = ServerKnob::ranged(data.clone());
    slow_knob.delay = Duration::from_millis(250);
    let srv_slow = FakeServer::start_http(slow_knob).await;

    let mut opts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    opts.max_active = 2;
    let m = Manager::new(opts).unwrap();
    let dir = tempfile::tempdir().unwrap();

    let doomed = m
        .add(add_opts(srv_doomed.url("/doomed.bin"), dir.path()))
        .unwrap();
    let slow = m
        .add(add_opts(srv_slow.url("/slow.bin"), dir.path()))
        .unwrap();

    let cancel = CancellationToken::new();
    m.start(cancel.clone());

    wait_for_bytes(&m, doomed).await;
    let doomed_final = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == doomed)
        .unwrap()
        .output_path
        .unwrap();
    let doomed_part = part_path(&doomed_final);
    assert!(doomed_part.exists());

    // Place a user-owned file at the unfinished download's planned final path.
    fs::write(&doomed_final, b"user-owned content").unwrap();

    // Call `remove(doomed, true)` from a plain OS thread (no Tokio runtime!).
    let m_thread = m.clone();
    std::thread::spawn(move || m_thread.remove(doomed, true).unwrap())
        .join()
        .expect("remove from non-Tokio thread panicked");

    // Doomed `.ndpart` must disappear promptly even while `slow` is still running.
    let deadline = Instant::now() + Duration::from_secs(3);
    while doomed_part.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !doomed_part.exists(),
        "removed download's .ndpart was not cleaned up while peer stayed active"
    );
    assert_eq!(
        fs::read(&doomed_final).unwrap(),
        b"user-owned content",
        "unfinished download deleted user's file at final_path"
    );

    // Let `slow` finish cleanly and verify byte-exactness.
    srv_slow.state.lock().unwrap().delay = Duration::ZERO;
    m.wait().await.unwrap();
    let slow_path = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == slow)
        .unwrap()
        .output_path
        .unwrap();
    assert_eq!(fs::read(&slow_path).unwrap(), data);

    // Also verify removing a paused unfinished download does not delete a file at final_path.
    srv_doomed.state.lock().unwrap().delay = Duration::from_millis(50);
    let paused_id = m
        .add(add_opts(srv_doomed.url("/paused.bin"), dir.path()))
        .unwrap();
    wait_for_bytes(&m, paused_id).await;
    m.pause(paused_id).unwrap();
    wait_for_state(&m, paused_id, |s| *s == DownloadState::Paused).await;
    let paused_final = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == paused_id)
        .unwrap()
        .output_path
        .unwrap();
    let paused_part = part_path(&paused_final);
    assert!(paused_part.exists());
    fs::write(&paused_final, b"keep me").unwrap();

    m.remove(paused_id, true).unwrap();
    assert!(!paused_part.exists());
    assert_eq!(fs::read(&paused_final).unwrap(), b"keep me");

    cancel.cancel();
}

#[tokio::test]
async fn canceled_and_removed_downloads_free_their_space_but_never_touch_a_newer_download() {
    let mut knob = ServerKnob::ranged(payload(1024 * 1024));
    knob.delay = Duration::from_millis(30);
    let srv = FakeServer::start_http(knob).await;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let part = dir.path().join("movie.bin.ndpart");
    let start = || {
        let m = Manager::new(ManagerOptions::with_store(Store::open(&db_path).unwrap())).unwrap();
        let cancel = CancellationToken::new();
        m.start(cancel.clone());
        (m, cancel)
    };

    // Cancel a paused download, then download the same file again.
    let (m, quit) = start();
    let old = m.add(add_opts(srv.url("/movie.bin"), dir.path())).unwrap();
    wait_for_bytes(&m, old).await;
    m.pause(old).unwrap();
    wait_for_state(&m, old, |s| *s == DownloadState::Paused).await;
    assert!(part.exists());
    m.cancel(old).unwrap();
    assert!(!part.exists());
    let new = m.add(add_opts(srv.url("/movie.bin"), dir.path())).unwrap();
    wait_for_completed_chunk(&m, new).await;
    m.pause(new).unwrap();
    wait_for_state(&m, new, |s| *s == DownloadState::Paused).await;
    assert!(part.exists());
    quit.cancel();
    let _ = m.wait().await;
    drop(m);

    // The old row must not claim the new download's file, also after a restart.
    let (m, quit) = start();
    m.remove(old, true).unwrap();
    assert!(part.exists());

    // Removing an unfinished download frees its space without being asked to.
    m.remove(new, false).unwrap();
    assert!(!part.exists());
    quit.cancel();
}

#[tokio::test]
async fn app_quit_saves_running_resumable_and_probing_as_paused_while_user_cancel_stays_canceled() {
    let data = payload(1024 * 1024); // 16 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(30);
    let srv = FakeServer::start_http(knob).await;

    let mut slow_probe_knob = ServerKnob::ranged(data.clone());
    slow_probe_knob.probe_delay = Duration::from_secs(5);
    let srv_probing = FakeServer::start_http(slow_probe_knob).await;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("quit-test.sqlite");

    let running_id;
    let probing_id;
    let canceled_id;
    {
        let store = Store::open(&db_path).unwrap();
        let mut opts = ManagerOptions::with_store(store);
        opts.max_active = 4;
        let m1 = Manager::new(opts).unwrap();

        let mut running_opts = add_opts(srv.url("/running.bin"), dir.path());
        running_opts.threads = Some(2);
        running_id = m1.add(running_opts).unwrap();
        probing_id = m1
            .add(add_opts(srv_probing.url("/probing.bin"), dir.path()))
            .unwrap();
        let mut canceled_opts = add_opts(srv.url("/canceled.bin"), dir.path());
        canceled_opts.threads = Some(2);
        canceled_id = m1.add(canceled_opts).unwrap();

        let quit_cancel = CancellationToken::new();
        m1.start(quit_cancel.clone());

        wait_for_completed_chunk(&m1, running_id).await;
        wait_for_bytes(&m1, canceled_id).await;
        // User explicitly cancels `canceled_id`.
        m1.cancel(canceled_id).unwrap();
        wait_for_state(&m1, canceled_id, |s| *s == DownloadState::Canceled).await;

        // Normal app quit cancels the queue token.
        quit_cancel.cancel();
        let _ = m1.wait().await;
    }

    // Reopen on a fresh Manager (simulating app restart):
    // `running_id` and `probing_id` must be Paused; `canceled_id` must stay Canceled.
    {
        let mut st = srv.state.lock().unwrap();
        st.delay = Duration::ZERO;
        st.served = 0;
    }
    let store2 = Store::open(&db_path).unwrap();
    let m2 = Manager::new(ManagerOptions::with_store(store2)).unwrap();
    let snaps = m2.snapshot();
    assert_eq!(
        snaps.iter().find(|r| r.id == running_id).unwrap().state,
        DownloadState::Paused
    );
    assert_eq!(
        snaps.iter().find(|r| r.id == probing_id).unwrap().state,
        DownloadState::Paused
    );
    assert_eq!(
        snaps.iter().find(|r| r.id == canceled_id).unwrap().state,
        DownloadState::Canceled
    );

    // Resuming `running_id` finishes byte-exact without refetching all 16 chunks.
    let cancel2 = CancellationToken::new();
    m2.start(cancel2.clone());
    m2.resume(running_id).unwrap();
    wait_for_state(&m2, running_id, |s| *s == DownloadState::Done).await;
    let final_path = m2
        .snapshot()
        .into_iter()
        .find(|r| r.id == running_id)
        .unwrap()
        .output_path
        .unwrap();
    assert_eq!(fs::read(&final_path).unwrap(), data);
    assert!(srv.state.lock().unwrap().served < 17);

    cancel2.cancel();
    let _ = m2.wait().await;
}

#[tokio::test]
async fn done_download_scrubs_cookies_from_sqlite_and_restricts_db_permissions() {
    let data = payload(64 * 1024);
    let srv = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;

    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("appdata");
    let db_path = db_dir.join("ndownloader.sqlite");

    // Pre-create with overly permissive modes on Unix to verify existing files are tightened too.
    fs::create_dir_all(&db_dir).unwrap();
    fs::write(&db_path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&db_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    let store = Store::open(&db_path).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&db_dir).unwrap().permissions().mode() & 0o777;
        let db_mode = fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "data dir should be owner-only 0700");
        assert_eq!(db_mode, 0o600, "sqlite file should be owner-only 0600");
    }

    let m = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();
    let mut req = RequestSpec::new(srv.url("/secret.bin"));
    req.cookies = Some("session=keep-until-done".into());
    let mut opts = AddOptions::new(req, dir.path().to_path_buf());
    opts.threads = Some(2);
    let id = m.add(opts).unwrap();

    // While queued, cookie is present in SQLite so resume/restart before completion works.
    assert_eq!(
        store
            .load_download(id)
            .unwrap()
            .unwrap()
            .request
            .cookies
            .as_deref(),
        Some("session=keep-until-done")
    );

    let cancel = CancellationToken::new();
    m.start(cancel.clone());
    m.wait().await.unwrap();
    cancel.cancel();

    // Once Done, cookies must be removed from both SQLite and in-memory snapshots.
    assert_eq!(
        store.load_download(id).unwrap().unwrap().request.cookies,
        None
    );
    let snap = m.snapshot().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(snap.state, DownloadState::Done);
    assert_eq!(snap.request.cookies, None);
}

#[tokio::test]
async fn resume_after_captive_portal_html_keeps_partial_and_later_retry_finishes() {
    let data = payload(1024 * 1024); // 16 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(25);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let m = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();

    let mut opts = add_opts(srv.url("/important.iso"), dir.path());
    opts.threads = Some(2);
    let id = m.add(opts).unwrap();

    let cancel = CancellationToken::new();
    m.start(cancel.clone());

    // Wait until at least one chunk is flushed, then pause.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(row) = m.snapshot().into_iter().find(|r| r.id == id)
            && !row.progress.completed_chunks.is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    m.pause(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Paused).await;

    let paused_snap = m.snapshot().into_iter().find(|r| r.id == id).unwrap();
    let planned_final = paused_snap.output_path.unwrap();
    let saved_part = part_path(&planned_final);
    let saved_chunks = store.load_completed_chunks(id).unwrap();
    assert!(saved_part.exists());
    assert!(!saved_chunks.is_empty());

    // Simulate a captive portal returning 200 OK with a tiny HTML login page.
    {
        let mut st = srv.state.lock().unwrap();
        st.accept_ranges = false;
        st.etag = None;
        st.delay = Duration::ZERO;
        st.data = b"<html><body>Please sign in to hotel Wi-Fi</body></html>".to_vec();
    }

    m.resume(id).unwrap();
    wait_for_state(&m, id, |s| matches!(s, DownloadState::Failed { .. })).await;

    let failed_snap = m.snapshot().into_iter().find(|r| r.id == id).unwrap();
    match &failed_snap.state {
        DownloadState::Failed { message } => {
            assert!(
                message.contains("partial file kept"),
                "expected partial-kept guidance in error message, got: {message}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(saved_part.exists(), "captive portal wiped .ndpart");
    assert!(
        !planned_final.exists(),
        "captive portal HTML was saved as final file"
    );
    assert_eq!(store.load_completed_chunks(id).unwrap(), saved_chunks);
    assert_eq!(failed_snap.progress.done, paused_snap.progress.done);

    // Restore the real server and Retry: must finish byte-exact without refetching saved chunks.
    {
        let mut st = srv.state.lock().unwrap();
        st.accept_ranges = true;
        st.etag = Some("\"v1\"".to_string());
        st.data = data.clone();
        st.served = 0;
    }

    m.retry(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Done).await;
    assert_eq!(fs::read(&planned_final).unwrap(), data);
    assert!(
        srv.state.lock().unwrap().served < 17,
        "retry refetched already-saved chunks"
    );

    cancel.cancel();
    let _ = m.wait().await;
}

#[tokio::test]
async fn removing_done_row_never_deletes_newer_downloads_part_or_shared_final() {
    let data = payload(512 * 1024);
    let srv = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let m = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();
    let cancel = CancellationToken::new();
    m.start(cancel.clone());

    // Download A finishes as `setup.zip`, then user moves `setup.zip` away.
    let id_a = m.add(add_opts(srv.url("/setup.zip"), dir.path())).unwrap();
    wait_for_state(&m, id_a, |s| *s == DownloadState::Done).await;
    assert_eq!(store.load_download(id_a).unwrap().unwrap().part_path, None);

    let setup_path = dir.path().join("setup.zip");
    fs::rename(&setup_path, dir.path().join("archived-setup.zip")).unwrap();

    // Start B with the same name (`setup.zip`) and pause it partway -> B owns `setup.zip.ndpart`.
    srv.state.lock().unwrap().delay = Duration::from_millis(30);
    let mut opts_b = add_opts(srv.url("/setup.zip"), dir.path());
    opts_b.threads = Some(2);
    let id_b = m.add(opts_b).unwrap();
    wait_for_bytes(&m, id_b).await;
    m.pause(id_b).unwrap();
    wait_for_state(&m, id_b, |s| *s == DownloadState::Paused).await;

    let b_part = part_path(&setup_path);
    assert!(b_part.exists());

    // Removing old Done row A with delete_files must NOT touch B's `.ndpart`!
    m.remove(id_a, true).unwrap();
    assert!(
        b_part.exists(),
        "removing old Done row deleted new download's .ndpart"
    );

    // Resume B -> finishes cleanly at `setup.zip`.
    srv.state.lock().unwrap().delay = Duration::ZERO;
    m.resume(id_b).unwrap();
    wait_for_state(&m, id_b, |s| *s == DownloadState::Done).await;
    assert_eq!(fs::read(&setup_path).unwrap(), data);

    // Also verify shared-final guard: if an older Done row shares the same final_path
    // as B, removing that old row with delete_files must NOT delete B's file.
    let db_path = dir.path().join("shared-final.sqlite");
    let store2 = Store::open(&db_path).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let req_json = serde_json::to_string(&RequestSpec::new(srv.url("/setup.zip"))).unwrap();
    for state in ["done", "done"] {
        conn.execute(
            "INSERT INTO downloads (
                 category, request_json, dir, threads, final_path, part_path,
                 state, speed_limit_bps, created_at_ms, updated_at_ms
             ) VALUES ('archives', ?1, ?2, 4, ?3, ?4, ?5, 0, 1, 1)",
            rusqlite::params![
                req_json,
                dir.path().to_string_lossy().as_ref(),
                setup_path.to_string_lossy().as_ref(),
                b_part.to_string_lossy().as_ref(),
                state,
            ],
        )
        .unwrap();
    }
    drop(conn);
    drop(store2);

    let store3 = Store::open(&db_path).unwrap();
    let m2 = Manager::new(ManagerOptions::with_store(store3)).unwrap();
    let ids: Vec<_> = m2.snapshot().into_iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), 2);
    m2.remove(ids[0], true).unwrap();
    assert!(
        setup_path.exists(),
        "removing Done row deleted final_path shared with another row"
    );

    cancel.cancel();
    let _ = m.wait().await;
}

#[test]
fn store_open_scrubs_cookies_only_from_done_rows_leaving_paused_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy-cookies.sqlite");

    // Initialize schema first, then inject pre-existing Done and Paused rows with cookies.
    drop(Store::open(&db_path).unwrap());
    let conn = rusqlite::Connection::open(&db_path).unwrap();

    let mut done_spec = RequestSpec::new("https://example.com/old.zip");
    done_spec.cookies = Some("session=stale-done-secret".into());
    let mut paused_spec = RequestSpec::new("https://example.com/in-progress.zip");
    paused_spec.cookies = Some("session=needed-for-resume".into());

    conn.execute(
        "INSERT INTO downloads (
             category, request_json, dir, threads, part_path, state,
             speed_limit_bps, created_at_ms, updated_at_ms
         ) VALUES ('archives', ?1, '/tmp', 4, '/tmp/old.zip.ndpart', 'done', 0, 1, 1)",
        rusqlite::params![serde_json::to_string(&done_spec).unwrap()],
    )
    .unwrap();
    let done_id = DownloadId(conn.last_insert_rowid());

    conn.execute(
        "INSERT INTO downloads (
             category, request_json, dir, threads, part_path, state,
             speed_limit_bps, created_at_ms, updated_at_ms
         ) VALUES ('archives', ?1, '/tmp', 4, '/tmp/in-progress.zip.ndpart', 'paused', 0, 1, 1)",
        rusqlite::params![serde_json::to_string(&paused_spec).unwrap()],
    )
    .unwrap();
    let paused_id = DownloadId(conn.last_insert_rowid());
    drop(conn);

    // Reopening Store must scrub Done row cookies & part_path, while keeping Paused row intact.
    let store = Store::open(&db_path).unwrap();
    let done_rec = store.load_download(done_id).unwrap().unwrap();
    let paused_rec = store.load_download(paused_id).unwrap().unwrap();
    assert_eq!(done_rec.request.cookies, None);
    assert_eq!(done_rec.part_path, None);
    assert_eq!(
        paused_rec.request.cookies.as_deref(),
        Some("session=needed-for-resume")
    );
    assert!(paused_rec.part_path.is_some());
}

#[tokio::test]
async fn unvalidated_rotating_redirect_restarts_cleanly_under_original_name() {
    let data = payload(512 * 1024); // 8 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.etag = None;
    knob.last_modified = None;
    knob.delay = Duration::from_millis(25);
    knob.redirect_from = Some("/archive.bin".into());
    knob.redirect_to = Some("/signed/archive.bin".into());
    knob.rotating_redirect = true;
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let m = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();

    let mut opts = add_opts(srv.url("/archive.bin"), dir.path());
    opts.threads = Some(2);
    let id = m.add(opts).unwrap();

    let cancel = CancellationToken::new();
    m.start(cancel.clone());

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(row) = m.snapshot().into_iter().find(|r| r.id == id)
            && !row.progress.completed_chunks.is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    m.pause(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Paused).await;

    let first_resolved = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
        .target
        .unwrap()
        .resolved_url;

    // Resume on same size with a fresh rotating URL and no validator:
    // restarts cleanly from chunk 0 under the original filename, no leftover `.ndpart`.
    srv.state.lock().unwrap().delay = Duration::ZERO;
    m.resume(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Done).await;

    let done_snap = m.snapshot().into_iter().find(|r| r.id == id).unwrap();
    assert_ne!(done_snap.target.unwrap().resolved_url, first_resolved);
    let expected_final = dir.path().join("archive.bin");
    assert_eq!(done_snap.output_path.unwrap(), expected_final);
    assert_eq!(fs::read(&expected_final).unwrap(), data);
    let entries: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["archive.bin".to_string()]);

    cancel.cancel();
    let _ = m.wait().await;
}

#[tokio::test]
async fn unvalidated_rotating_redirect_with_changed_size_fails_and_keeps_partial() {
    let data = payload(512 * 1024); // 8 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.etag = None;
    knob.last_modified = None;
    knob.delay = Duration::from_millis(25);
    knob.redirect_from = Some("/archive.bin".into());
    knob.redirect_to = Some("/signed/archive.bin".into());
    knob.rotating_redirect = true;
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let m = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();

    let mut opts = add_opts(srv.url("/archive.bin"), dir.path());
    opts.threads = Some(2);
    let id = m.add(opts).unwrap();

    let cancel = CancellationToken::new();
    m.start(cancel.clone());

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(row) = m.snapshot().into_iter().find(|r| r.id == id)
            && !row.progress.completed_chunks.is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    m.pause(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Paused).await;

    let planned_final = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
        .output_path
        .unwrap();
    let saved_part = part_path(&planned_final);
    let saved_chunks = store.load_completed_chunks(id).unwrap();
    assert!(saved_part.exists());
    assert!(!saved_chunks.is_empty());

    // Change the remote file size before resuming -> MUST fail with ContentChanged and keep partial.
    {
        let mut st = srv.state.lock().unwrap();
        st.delay = Duration::ZERO;
        st.data = payload(768 * 1024);
    }
    m.resume(id).unwrap();
    wait_for_state(&m, id, |s| matches!(s, DownloadState::Failed { .. })).await;

    assert!(saved_part.exists(), "changed size wiped .ndpart");
    assert!(!planned_final.exists());
    assert_eq!(store.load_completed_chunks(id).unwrap(), saved_chunks);

    cancel.cancel();
    let _ = m.wait().await;
}

#[tokio::test]
async fn cancel_and_quit_during_post_stall_retry_wait_and_probe_are_not_stalled() {
    let data = payload(512 * 1024); // 8 chunks
    let mut knob = ServerKnob::ranged(data);
    knob.hang_after = Some(16 * 1024);
    let srv = FakeServer::start_http(knob).await;
    let dir = tempfile::tempdir().unwrap();

    // 1. Cancel during post-stall retry wait -> Canceled + .ndpart deleted.
    {
        let mut mopts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
        mopts.stall_timeout = Duration::from_millis(200);
        mopts.retry_waits = vec![Duration::from_secs(30)];
        let m = Manager::new(mopts).unwrap();
        let quit = CancellationToken::new();
        m.start(quit.clone());

        let mut opts = add_opts(srv.url("/stall-cancel.bin"), dir.path());
        opts.threads = Some(1);
        let id = m.add(opts).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if m.snapshot()
                .into_iter()
                .find(|r| r.id == id)
                .is_some_and(|r| r.progress.retry.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let part = dir.path().join("stall-cancel.bin.ndpart");
        assert!(part.exists());

        m.cancel(id).unwrap();
        wait_for_state(&m, id, |s| *s == DownloadState::Canceled).await;
        assert!(!part.exists(), "cancel during retry wait left .ndpart");

        quit.cancel();
        let _ = m.wait().await;
    }

    // 2. App quit during post-stall retry wait -> saved as Paused, keeping .ndpart.
    {
        let db_path = dir.path().join("stall-quit.sqlite");
        let mut mopts = ManagerOptions::with_store(Store::open(&db_path).unwrap());
        mopts.stall_timeout = Duration::from_millis(200);
        mopts.retry_waits = vec![Duration::from_secs(30)];
        let m = Manager::new(mopts).unwrap();
        let quit = CancellationToken::new();
        m.start(quit.clone());

        let mut opts = add_opts(srv.url("/stall-quit.bin"), dir.path());
        opts.threads = Some(1);
        let id = m.add(opts).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if m.snapshot()
                .into_iter()
                .find(|r| r.id == id)
                .is_some_and(|r| r.progress.retry.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        quit.cancel();
        let _ = m.wait().await;
        let snap = m.snapshot().into_iter().find(|r| r.id == id).unwrap();
        assert_eq!(snap.state, DownloadState::Paused);
        assert!(dir.path().join("stall-quit.bin.ndpart").exists());
    }

    // 3. Cancel during probe after an earlier stall -> Canceled, not Stalled.
    {
        let mut mopts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
        mopts.stall_timeout = Duration::from_millis(200);
        mopts.retry_waits = Vec::new();
        let m = Manager::new(mopts).unwrap();
        let quit = CancellationToken::new();
        m.start(quit.clone());

        let mut opts = add_opts(srv.url("/stall-then-probe.bin"), dir.path());
        opts.threads = Some(1);
        let id = m.add(opts).unwrap();
        wait_for_state(&m, id, |s| matches!(s, DownloadState::Failed { .. })).await;

        {
            let mut st = srv.state.lock().unwrap();
            st.served = 0;
            st.probe_delay = Duration::from_secs(5);
        }
        m.retry(id).unwrap();
        wait_for_state(&m, id, |s| *s == DownloadState::Running).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        m.cancel(id).unwrap();
        wait_for_state(&m, id, |s| *s == DownloadState::Canceled).await;

        quit.cancel();
        let _ = m.wait().await;
    }
}

#[tokio::test]
async fn canceling_paused_row_never_deletes_newer_downloads_part_file() {
    let data = payload(512 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(25);
    let srv = FakeServer::start_http(knob).await;
    let dir = tempfile::tempdir().unwrap();

    let m = Manager::new(ManagerOptions::with_store(Store::open_in_memory().unwrap())).unwrap();
    let quit = CancellationToken::new();
    m.start(quit.clone());

    let old = m.add(add_opts(srv.url("/same.bin"), dir.path())).unwrap();
    wait_for_completed_chunk(&m, old).await;
    m.pause(old).unwrap();
    wait_for_state(&m, old, |s| *s == DownloadState::Paused).await;

    // User deletes the paused download's .ndpart by hand and starts a new one.
    let part = dir.path().join("same.bin.ndpart");
    fs::remove_file(&part).unwrap();

    let newer = m.add(add_opts(srv.url("/same.bin"), dir.path())).unwrap();
    wait_for_completed_chunk(&m, newer).await;
    m.pause(newer).unwrap();
    wait_for_state(&m, newer, |s| *s == DownloadState::Paused).await;
    assert!(part.exists());

    // Canceling the old row must NOT delete the newer row's live .ndpart.
    m.cancel(old).unwrap();
    assert!(part.exists(), "cancel deleted another download's .ndpart");

    srv.state.lock().unwrap().delay = Duration::ZERO;
    m.resume(newer).unwrap();
    wait_for_state(&m, newer, |s| *s == DownloadState::Done).await;
    assert_eq!(fs::read(dir.path().join("same.bin")).unwrap(), data);

    quit.cancel();
    let _ = m.wait().await;
}

#[tokio::test]
async fn concurrent_downloads_share_free_space_budget() {
    let data = payload(1024 * 1024); // 1 MiB each
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(40);
    let srv = FakeServer::start_http(knob).await;
    let dir = tempfile::tempdir().unwrap();

    let mut mopts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    mopts.max_active = 2;
    mopts.space = Some(ndownloader_core::file::SpaceReservations::with_available_cap(1_500_000));
    let m = Manager::new(mopts).unwrap();
    let quit = CancellationToken::new();
    m.start(quit.clone());

    let a = m.add(add_opts(srv.url("/first.bin"), dir.path())).unwrap();
    let b = m.add(add_opts(srv.url("/second.bin"), dir.path())).unwrap();
    let _ = m.wait().await;
    quit.cancel();

    let snaps = m.snapshot();
    let sa = &snaps.iter().find(|r| r.id == a).unwrap().state;
    let sb = &snaps.iter().find(|r| r.id == b).unwrap().state;
    let done_count = [sa, sb]
        .into_iter()
        .filter(|s| **s == DownloadState::Done)
        .count();
    let space_failed = [sa, sb]
        .into_iter()
        .filter(|s| matches!(s, DownloadState::Failed { message } if message.contains("not enough disk space")))
        .count();
    assert_eq!(done_count, 1, "states: a={sa:?}, b={sb:?}");
    assert_eq!(space_failed, 1, "states: a={sa:?}, b={sb:?}");
    assert!(!dir.path().join("first.bin.ndpart").exists());
    assert!(!dir.path().join("second.bin.ndpart").exists());
}

#[tokio::test]
async fn resuming_preallocated_v0_5_1_partial_file_finishes_byte_exact() {
    let data = payload(512 * 1024); // 8 chunks of 64 KiB
    let srv = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("v051.sqlite");
    let final_path = dir.path().join("legacy.bin");
    let part = part_path(&final_path);

    // Build an unfinished v0.5.1 state: full-length non-sparse preallocated .ndpart
    // with chunk 0 written (writes real blocks on Unix too, matching Windows NTFS v0.5.1).
    let mut prealloc = vec![0u8; data.len()];
    prealloc[..64 * 1024].copy_from_slice(&data[..64 * 1024]);
    fs::write(&part, &prealloc).unwrap();

    let store = Store::open(&db_path).unwrap();
    let id = store
        .insert_download(&ndownloader_core::store::NewDownloadRecord {
            package_id: None,
            category: ndownloader_core::Category::General,
            request: RequestSpec::new(srv.url("/legacy.bin")),
            dir: dir.path().to_path_buf(),
            threads: 4,
            chunk_size_override: Some(64 * 1024),
            speed_limit_bps: 0,
        })
        .unwrap();
    store
        .save_resolved_target(
            id,
            &ndownloader_core::DownloadTarget {
                resolved_url: srv.url("/legacy.bin"),
                filename: "legacy.bin".into(),
                size: Some(data.len() as u64),
                resumable: true,
                validator: Some("\"v1\"".into()),
            },
            &final_path,
            &part,
            Some(64 * 1024),
            ndownloader_core::Category::General,
        )
        .unwrap();
    store.mark_chunks_complete(id, &[0]).unwrap();
    store.update_state(id, &DownloadState::Paused).unwrap();
    drop(store);

    // Even with a tight free-space cap (< file size), the already-allocated v0.5.1
    // file needs 0 extra bytes and resumes cleanly to byte-exact completion.
    let mut mopts = ManagerOptions::with_store(Store::open(&db_path).unwrap());
    mopts.space = Some(ndownloader_core::file::SpaceReservations::with_available_cap(64 * 1024));
    let m = Manager::new(mopts).unwrap();
    let quit = CancellationToken::new();
    m.start(quit.clone());
    m.resume(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Done).await;
    quit.cancel();
    let _ = m.wait().await;

    assert_eq!(fs::read(&final_path).unwrap(), data);
    assert!(!part.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_surfaces_error_when_unfinished_file_cannot_be_deleted() {
    let data = payload(1024 * 1024);
    let mut knob = ServerKnob::ranged(data);
    knob.delay = Duration::from_millis(30);
    let srv = FakeServer::start_http(knob).await;
    let dir = tempfile::tempdir().unwrap();

    let m = Manager::new(ManagerOptions::with_store(Store::open_in_memory().unwrap())).unwrap();
    let quit = CancellationToken::new();
    m.start(quit.clone());

    let id = m.add(add_opts(srv.url("/locked.bin"), dir.path())).unwrap();
    wait_for_completed_chunk(&m, id).await;
    m.pause(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Paused).await;

    // Replace the .ndpart path with a non-empty directory so `remove_file` fails with EISDIR/EPERM.
    let part = dir.path().join("locked.bin.ndpart");
    fs::remove_file(&part).unwrap();
    fs::create_dir(&part).unwrap();
    fs::write(part.join("blocker"), b"x").unwrap();

    let err = m.cancel(id).unwrap_err();
    assert!(
        matches!(err, ndownloader_core::CoreError::Io(_)),
        "expected Io error when delete fails, got {err:?}"
    );

    // Part path was kept after the failed delete, so unlocking and calling Remove cleans it up.
    fs::remove_dir_all(&part).unwrap();
    fs::write(&part, b"leftover").unwrap();
    m.remove(id, false).unwrap();
    assert!(
        !part.exists(),
        "Remove should retry deleting the kept .ndpart path"
    );

    quit.cancel();
    let _ = m.wait().await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_running_download_surfaces_cleanup_error_and_keeps_part_path_for_remove() {
    let data = payload(2 * 1024 * 1024);
    let mut knob = ServerKnob::ranged(data);
    knob.delay = Duration::from_millis(40);
    let srv = FakeServer::start_http(knob).await;
    let dir = tempfile::tempdir().unwrap();

    let m = Manager::new(ManagerOptions::with_store(Store::open_in_memory().unwrap())).unwrap();
    let quit = CancellationToken::new();
    m.start(quit.clone());

    let id = m
        .add(add_opts(srv.url("/running-locked.bin"), dir.path()))
        .unwrap();
    wait_for_completed_chunk(&m, id).await;

    // While the download is still running, swap the .ndpart path for a non-empty dir
    // so the background cancel cleanup fails with EISDIR/EPERM.
    let part = dir.path().join("running-locked.bin.ndpart");
    fs::remove_file(&part).unwrap();
    fs::create_dir(&part).unwrap();
    fs::write(part.join("blocker"), b"x").unwrap();

    m.cancel(id).unwrap();
    wait_for_state(&m, id, |s| *s == DownloadState::Canceled).await;
    // Cleanup now finishes before transitioning to Canceled, so the error is ready immediately.
    let errs = m.take_cleanup_errors();
    assert!(
        !errs.is_empty(),
        "background delete failure after canceling a running download must be reported"
    );
    assert!(
        errs[0].contains("running-locked.bin.ndpart"),
        "cleanup error should include file name, got {:?}",
        errs[0]
    );

    // Replace the blocker directory with a regular file: Remove must still know the path and delete it.
    fs::remove_dir_all(&part).unwrap();
    fs::write(&part, b"leftover").unwrap();
    m.remove(id, false).unwrap();
    assert!(
        !part.exists(),
        "Remove should delete the .ndpart whose path was preserved after failed cancel cleanup"
    );

    quit.cancel();
    let _ = m.wait().await;
}

#[tokio::test]
async fn manual_part_delete_then_cancel_or_remove_second_download_never_corrupts_first() {
    for remove_second in [false, true] {
        let data = payload(1024 * 1024); // 16 chunks of 64 KiB
        let mut knob = ServerKnob::ranged(data.clone());
        knob.delay = Duration::from_millis(20);
        let srv = FakeServer::start_http(knob).await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("stale-owner.sqlite");

        let store = Store::open(&db_path).unwrap();
        let m = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();
        let quit = CancellationToken::new();
        m.start(quit.clone());

        // 1. Download A makes partial progress and pauses.
        let id_a = m.add(add_opts(srv.url("/same.bin"), dir.path())).unwrap();
        wait_for_completed_chunk(&m, id_a).await;
        m.pause(id_a).unwrap();
        wait_for_state(&m, id_a, |s| *s == DownloadState::Paused).await;

        let part = dir.path().join("same.bin.ndpart");
        assert!(part.exists());
        assert!(
            !store.load_completed_chunks(id_a).unwrap().is_empty(),
            "A should have saved chunks before manual delete"
        );

        // 2. User deletes A's .ndpart by hand.
        fs::remove_file(&part).unwrap();

        // 3. User adds the same link as B, which creates a fresh `same.bin.ndpart`.
        let id_b = m.add(add_opts(srv.url("/same.bin"), dir.path())).unwrap();
        wait_for_completed_chunk(&m, id_b).await;

        // A's stale claim and saved chunks must already be cleared in memory and SQLite.
        let rec_a = store.load_download(id_a).unwrap().unwrap();
        assert!(
            rec_a.part_path.is_none(),
            "A's stale part_path should be cleared when B creates the file"
        );
        assert!(
            store.load_completed_chunks(id_a).unwrap().is_empty(),
            "A's stale completed chunks should be cleared in SQLite"
        );

        // 4. Cancel or remove B: B's .ndpart must actually be removed from disk.
        if remove_second {
            m.remove(id_b, false).unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while part.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } else {
            m.cancel(id_b).unwrap();
            wait_for_state(&m, id_b, |s| *s == DownloadState::Canceled).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while part.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        assert!(
            !part.exists(),
            "B's .ndpart must be deleted when B is {} (remove_second={remove_second})",
            if remove_second { "removed" } else { "canceled" }
        );

        // 5. Resume A: A must re-download cleanly from scratch and finish byte-exact.
        srv.state.lock().unwrap().delay = Duration::ZERO;
        m.resume(id_a).unwrap();
        wait_for_state(&m, id_a, |s| *s == DownloadState::Done).await;

        let final_path = dir.path().join("same.bin");
        assert_eq!(
            fs::read(&final_path).unwrap(),
            data,
            "resumed A must be 100% byte-exact (remove_second={remove_second})"
        );
        assert!(!part.exists());

        quit.cancel();
        let _ = m.wait().await;
    }
}

#[tokio::test]
async fn deleting_part_during_retry_wait_restarts_from_zero_byte_exact() {
    let data = payload(512 * 1024); // 8 chunks of 64 KiB
    let mut knob = ServerKnob::ranged(data.clone());
    // Finish chunk 0, then stall partway through chunk 1 so the download saves chunk 0
    // and enters `wait_to_retry`.
    knob.hang_after = Some(100 * 1024);
    let srv = FakeServer::start_http(knob).await;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("retry-delete.sqlite");
    let store = Store::open(&db_path).unwrap();

    let mut mopts = ManagerOptions::with_store(store.clone());
    mopts.stall_timeout = Duration::from_millis(250);
    mopts.retry_waits = vec![Duration::from_millis(300)];
    mopts.max_retries = 0;
    let m = Manager::new(mopts).unwrap();
    let quit = CancellationToken::new();
    m.start(quit.clone());

    let mut opts = add_opts(srv.url("/retry-del.bin"), dir.path());
    opts.threads = Some(1);
    let id = m.add(opts).unwrap();

    // Wait until the download stalls and enters the retry countdown.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(snap) = m.snapshot().into_iter().find(|r| r.id == id)
            && snap.progress.retry.is_some()
        {
            assert!(
                !snap.progress.completed_chunks.is_empty(),
                "expected at least one saved chunk before deleting .ndpart"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for retry wait"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Delete the .ndpart by hand while waiting to retry, then unstall the server.
    let part = dir.path().join("retry-del.bin.ndpart");
    assert!(part.exists());
    fs::remove_file(&part).unwrap();
    srv.state.lock().unwrap().hang_after = None;

    wait_for_state(&m, id, |s| *s == DownloadState::Done).await;
    let final_path = m
        .snapshot()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
        .output_path
        .unwrap();
    assert_eq!(
        fs::read(&final_path).unwrap(),
        data,
        "deleted .ndpart during retry wait must restart from chunk 0 without zeroed bytes"
    );
    assert!(!part.exists());

    quit.cancel();
    let _ = m.wait().await;
}

#[tokio::test]
async fn running_probing_or_retrying_claim_is_treated_as_taken_by_new_download() {
    let data_a: Vec<u8> = payload(512 * 1024);
    let data_b: Vec<u8> = data_a.iter().map(|b| b ^ 0xFF).collect();
    assert_ne!(data_a, data_b);

    // Case 1: Row A is Running and probing after its .ndpart was deleted by hand;
    // Row B from a second server with the same filename must get "same (1).bin".
    {
        let mut knob_a = ServerKnob::ranged(data_a.clone());
        knob_a.etag = Some("\"server-a\"".into());
        knob_a.delay = Duration::from_millis(15);
        let srv_a = FakeServer::start_http(knob_a).await;

        let mut knob_b = ServerKnob::ranged(data_b.clone());
        knob_b.etag = Some("\"server-b\"".into());
        let srv_b = FakeServer::start_http(knob_b).await;

        let dir = tempfile::tempdir().unwrap();
        let m = Manager::new(ManagerOptions::with_store(Store::open_in_memory().unwrap())).unwrap();
        let quit = CancellationToken::new();
        m.start(quit.clone());

        let id_a = m.add(add_opts(srv_a.url("/same.bin"), dir.path())).unwrap();
        wait_for_completed_chunk(&m, id_a).await;
        m.pause(id_a).unwrap();
        wait_for_state(&m, id_a, |s| *s == DownloadState::Paused).await;

        let part = dir.path().join("same.bin.ndpart");
        fs::remove_file(&part).unwrap();

        // Hold A in its resumed probe while B starts and reserves a file.
        {
            let mut st = srv_a.state.lock().unwrap();
            st.served = 0;
            st.probe_delay = Duration::from_millis(350);
            st.delay = Duration::ZERO;
        }
        m.resume(id_a).unwrap();
        wait_for_state(&m, id_a, |s| *s == DownloadState::Running).await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        let id_b = m.add(add_opts(srv_b.url("/same.bin"), dir.path())).unwrap();
        wait_for_state(&m, id_b, |s| *s == DownloadState::Done).await;
        wait_for_state(&m, id_a, |s| *s == DownloadState::Done).await;

        let snaps = m.snapshot();
        let out_a = snaps
            .iter()
            .find(|r| r.id == id_a)
            .unwrap()
            .output_path
            .clone()
            .unwrap();
        let out_b = snaps
            .iter()
            .find(|r| r.id == id_b)
            .unwrap()
            .output_path
            .clone()
            .unwrap();
        assert_ne!(out_a, out_b);
        assert_eq!(out_b.file_name().unwrap(), "same (1).bin");
        assert_eq!(fs::read(&out_a).unwrap(), data_a);
        assert_eq!(fs::read(&out_b).unwrap(), data_b);

        quit.cancel();
        let _ = m.wait().await;
    }

    // Case 2: Row A is Running and waiting to retry after its .ndpart was deleted;
    // Row B from a second server with the same filename must get "same (1).bin".
    {
        let mut knob_a = ServerKnob::ranged(data_a.clone());
        knob_a.etag = Some("\"retry-a\"".into());
        knob_a.hang_after = Some(100 * 1024);
        let srv_a = FakeServer::start_http(knob_a).await;

        let mut knob_b = ServerKnob::ranged(data_b.clone());
        knob_b.etag = Some("\"retry-b\"".into());
        let srv_b = FakeServer::start_http(knob_b).await;

        let dir = tempfile::tempdir().unwrap();
        let mut mopts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
        mopts.stall_timeout = Duration::from_millis(250);
        mopts.retry_waits = vec![Duration::from_millis(400)];
        mopts.max_retries = 0;
        let m = Manager::new(mopts).unwrap();
        let quit = CancellationToken::new();
        m.start(quit.clone());

        let mut opts_a = add_opts(srv_a.url("/same.bin"), dir.path());
        opts_a.threads = Some(1);
        let id_a = m.add(opts_a).unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(snap) = m.snapshot().into_iter().find(|r| r.id == id_a)
                && snap.progress.retry.is_some()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for A's retry wait"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let part = dir.path().join("same.bin.ndpart");
        fs::remove_file(&part).unwrap();

        let id_b = m.add(add_opts(srv_b.url("/same.bin"), dir.path())).unwrap();
        wait_for_state(&m, id_b, |s| *s == DownloadState::Done).await;

        srv_a.state.lock().unwrap().hang_after = None;
        wait_for_state(&m, id_a, |s| *s == DownloadState::Done).await;

        let snaps = m.snapshot();
        let out_a = snaps
            .iter()
            .find(|r| r.id == id_a)
            .unwrap()
            .output_path
            .clone()
            .unwrap();
        let out_b = snaps
            .iter()
            .find(|r| r.id == id_b)
            .unwrap()
            .output_path
            .clone()
            .unwrap();
        assert_ne!(out_a, out_b);
        assert_eq!(out_b.file_name().unwrap(), "same (1).bin");
        assert_eq!(fs::read(&out_a).unwrap(), data_a);
        assert_eq!(fs::read(&out_b).unwrap(), data_b);

        quit.cancel();
        let _ = m.wait().await;
    }
}

#[test]
fn concurrent_same_name_start_cancel_retry_never_deadlocks() {
    use std::sync::{Arc, Mutex, mpsc};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let handle = rt.handle().clone();
    let (done_tx, done_rx) = mpsc::channel();

    let runner = std::thread::spawn(move || {
        let data = payload(128 * 1024);
        let mut knob = ServerKnob::ranged(data.clone());
        knob.delay = Duration::from_millis(1);
        let srv = handle.block_on(FakeServer::start_http(knob));
        let url = srv.url("/stress.bin");
        let dir = tempfile::tempdir().unwrap();

        let mut mopts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
        mopts.max_active = 8;
        mopts.max_conns = 16;
        mopts.per_host = 16;
        let m = Manager::new(mopts).unwrap();
        let quit = CancellationToken::new();
        {
            let _enter = handle.enter();
            m.start(quit.clone());
        }

        let ids: Arc<Mutex<Vec<DownloadId>>> = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..8 {
            let id = m.add(add_opts(url.clone(), dir.path())).unwrap();
            ids.lock().unwrap().push(id);
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut workers = Vec::new();
        for worker_idx in 0..4usize {
            let m = m.clone();
            let ids = Arc::clone(&ids);
            let url = url.clone();
            let dir_path = dir.path().to_path_buf();
            workers.push(std::thread::spawn(move || {
                let mut step = worker_idx.wrapping_mul(97);
                while std::time::Instant::now() < deadline {
                    step = step.wrapping_add(1);
                    let picked = {
                        let list = ids.lock().unwrap();
                        if list.is_empty() {
                            None
                        } else {
                            Some(list[step % list.len()])
                        }
                    };
                    match (worker_idx + step) % 5 {
                        0 => {
                            let len = ids.lock().unwrap().len();
                            if len < 16
                                && let Ok(id) = m.add(add_opts(url.clone(), &dir_path))
                            {
                                ids.lock().unwrap().push(id);
                            }
                        }
                        1 => {
                            if let Some(id) = picked {
                                let _ = m.cancel(id);
                            }
                        }
                        2 => {
                            if let Some(id) = picked {
                                let _ = m.retry(id);
                            }
                        }
                        3 => {
                            if let Some(id) = picked
                                && m.remove(id, false).is_ok()
                            {
                                ids.lock().unwrap().retain(|&x| x != id);
                            }
                        }
                        _ => {
                            let _ = m.snapshot();
                        }
                    }
                }
            }));
        }

        for w in workers {
            w.join().unwrap();
        }
        // Guarantee at least one file completes even on slow runners where the
        // hammer threads canceled every download during the 2-second burst.
        let final_id = m.add(add_opts(url, dir.path())).unwrap();
        handle.block_on(wait_for_state(&m, final_id, |s| *s == DownloadState::Done));

        quit.cancel();
        let _ = handle.block_on(m.wait());

        let mut finished_files = 0usize;
        for entry in fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "ndpart") {
                continue;
            }
            assert_eq!(
                fs::read(&path).unwrap(),
                data,
                "finished file {path:?} had corrupted bytes"
            );
            finished_files += 1;
        }
        assert!(
            finished_files >= 1,
            "expected at least one completed file during concurrent stress run"
        );
        let _ = done_tx.send(());
    });

    match done_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(()) => {
            runner.join().unwrap();
            drop(rt);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            drop(rt);
            if let Err(payload) = runner.join() {
                std::panic::resume_unwind(payload);
            }
            panic!("runner thread exited without sending completion signal");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Do not block in `Runtime::drop` if worker threads are deadlocked.
            rt.shutdown_background();
            panic!(
                "concurrent same-name start/cancel/retry/remove/snapshot deadlocked (exceeded 30s)"
            );
        }
    }
}

#[tokio::test]
async fn startup_deduplicates_legacy_shared_part_path_for_cancel_and_resume() {
    let data = payload(512 * 1024); // 8 chunks of 64 KiB
    let srv = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;

    for cancel_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-shared.sqlite");
        let shared_final = dir.path().join("legacy.bin");
        let shared_part = dir.path().join("legacy.bin.ndpart");
        // Write bogus bytes (and a larger size) into the ambiguous shared .ndpart.
        fs::write(&shared_part, vec![0xEE; data.len() + 4096]).unwrap();

        let store = Store::open(&db_path).unwrap();
        let url = srv.url("/legacy.bin");
        let mut ids = Vec::new();
        for _ in 0..2 {
            let id = store
                .insert_download(&ndownloader_core::store::NewDownloadRecord {
                    package_id: None,
                    category: ndownloader_core::Category::General,
                    request: RequestSpec::new(&url),
                    dir: dir.path().to_path_buf(),
                    threads: 2,
                    chunk_size_override: Some(64 * 1024),
                    speed_limit_bps: 0,
                })
                .unwrap();
            store
                .save_resolved_target(
                    id,
                    &ndownloader_core::DownloadTarget {
                        resolved_url: url.clone(),
                        filename: "legacy.bin".into(),
                        size: Some(data.len() as u64),
                        resumable: true,
                        validator: Some("\"v1\"".into()),
                    },
                    &shared_final,
                    &shared_part,
                    Some(64 * 1024),
                    ndownloader_core::Category::General,
                )
                .unwrap();
            store.mark_chunks_complete(id, &[0, 1, 2]).unwrap();
            store.update_state(id, &DownloadState::Paused).unwrap();
            ids.push(id);
        }
        drop(store);

        let store2 = Store::open(&db_path).unwrap();
        let m = Manager::new(ManagerOptions::with_store(store2.clone())).unwrap();

        // Both rows must have cleared chunks, and only the first keeps part_path.
        assert!(store2.load_completed_chunks(ids[0]).unwrap().is_empty());
        assert!(store2.load_completed_chunks(ids[1]).unwrap().is_empty());
        assert_eq!(
            store2.load_download(ids[0]).unwrap().unwrap().part_path,
            Some(shared_part.clone())
        );
        assert!(
            store2
                .load_download(ids[1])
                .unwrap()
                .unwrap()
                .part_path
                .is_none()
        );

        let quit = CancellationToken::new();
        m.start(quit.clone());

        let (to_cancel, to_resume) = if cancel_first {
            (ids[0], ids[1])
        } else {
            (ids[1], ids[0])
        };
        m.cancel(to_cancel).unwrap();
        m.resume(to_resume).unwrap();
        wait_for_state(&m, to_resume, |s| *s == DownloadState::Done).await;

        let out = m
            .snapshot()
            .into_iter()
            .find(|r| r.id == to_resume)
            .unwrap()
            .output_path
            .unwrap();
        assert_eq!(
            fs::read(&out).unwrap(),
            data,
            "resumed row must be byte-exact after startup dedup (cancel_first={cancel_first})"
        );
        assert!(!shared_part.exists());

        quit.cancel();
        let _ = m.wait().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_then_retry_and_cancel_remove_readd_finish_without_cleanup_race() {
    let data = payload(1024 * 1024); // 16 chunks of 64 KiB (4 chunks per worker)
    let srv = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;
    let dir = tempfile::tempdir().unwrap();

    let mut mopts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    mopts.stall_timeout = Duration::from_secs(60);
    let m = Manager::new(mopts).unwrap();
    let quit = CancellationToken::new();
    m.start(quit.clone());

    // 1. Cancel then immediate Retry: watch `m.snapshot()` tightly on a multi-threaded
    // runtime so `.ndpart` must already be deleted the instant state becomes `Canceled`.
    // Each worker completes 1 chunk (64 KiB -> 4 chunks flush immediately) then hangs at
    // 100 KiB, so the download can never finish before `cancel()` fires.
    for round in 0..20 {
        {
            let mut st = srv.state.lock().unwrap();
            st.served = 0;
            st.hang_after = Some(100 * 1024);
        }
        let name = format!("/retry-race-{round}.bin");
        let part = dir.path().join(format!("retry-race-{round}.bin.ndpart"));
        let id = m.add(add_opts(srv.url(&name), dir.path())).unwrap();
        wait_for_completed_chunk(&m, id).await;
        assert!(part.exists());

        m.cancel(id).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if m.snapshot()
                .into_iter()
                .any(|r| r.id == id && r.state == DownloadState::Canceled)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "download {id:?} did not reach Canceled"
            );
            std::thread::yield_now();
        }
        assert!(
            !part.exists(),
            ".ndpart must already be deleted before state becomes Canceled"
        );

        srv.state.lock().unwrap().hang_after = None;
        m.retry(id).unwrap();
        wait_for_state(&m, id, |s| *s == DownloadState::Done).await;
        let out = m
            .snapshot()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap()
            .output_path
            .unwrap();
        assert_eq!(fs::read(&out).unwrap(), data);
    }

    // 2. Cancel, immediate Remove (while still Running/cleaning up), then Add again:
    // only one cleanup deletes the old `.ndpart`, and the new download finishes byte-exact.
    for round in 0..10 {
        {
            let mut st = srv.state.lock().unwrap();
            st.served = 0;
            st.hang_after = Some(100 * 1024);
        }
        let name = format!("/readd-race-{round}.bin");
        let id1 = m.add(add_opts(srv.url(&name), dir.path())).unwrap();
        wait_for_completed_chunk(&m, id1).await;

        srv.state.lock().unwrap().hang_after = None;
        m.cancel(id1).unwrap();
        m.remove(id1, false).unwrap();
        let id2 = m.add(add_opts(srv.url(&name), dir.path())).unwrap();

        wait_for_state(&m, id2, |s| *s == DownloadState::Done).await;
        let out = m
            .snapshot()
            .into_iter()
            .find(|r| r.id == id2)
            .unwrap()
            .output_path
            .unwrap();
        assert_eq!(fs::read(&out).unwrap(), data);
    }

    assert!(
        m.take_cleanup_errors().is_empty(),
        "concurrent cancel/remove must not trigger double-delete cleanup errors"
    );

    quit.cancel();
    let _ = m.wait().await;
}

#[tokio::test]
async fn cancelled_shutdown_restarts_manager_resumes_interrupted_downloads_and_keeps_user_paused() {
    let data = payload(384 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.hang_after = Some(100 * 1024);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let mut opts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    opts.max_active = 2;
    let m = Manager::new(opts).unwrap();

    let running_id = m
        .add(add_opts(srv.url("/running.bin"), dir.path()))
        .unwrap();
    let mut paused_opts = add_opts(srv.url("/user-paused.bin"), dir.path());
    paused_opts.start_paused = true;
    let user_paused_id = m.add(paused_opts).unwrap();

    let first_cancel = CancellationToken::new();
    m.start(first_cancel.clone());
    wait_for_completed_chunk(&m, running_id).await;

    // Simulate WM_QUERYENDSESSION: snapshot running IDs, cancel queue, flush state.
    let interrupted: Vec<DownloadId> = m
        .snapshot()
        .into_iter()
        .filter(|r| r.state == DownloadState::Running)
        .map(|r| r.id)
        .collect();
    assert_eq!(interrupted, vec![running_id]);

    first_cancel.cancel();
    let _ = m.wait().await;

    let snap = m.snapshot();
    assert_eq!(
        snap.iter().find(|r| r.id == running_id).unwrap().state,
        DownloadState::Paused
    );
    assert_eq!(
        snap.iter().find(|r| r.id == user_paused_id).unwrap().state,
        DownloadState::Paused
    );

    // Simulate WM_ENDSESSION (wParam = 0): shutdown was cancelled; unblock server,
    // resume only interrupted downloads, restart scheduler, and enqueue a new download.
    srv.state.lock().unwrap().hang_after = None;
    for id in interrupted {
        let _ = m.resume(id);
    }
    let second_cancel = CancellationToken::new();
    m.start(second_cancel.clone());
    let fresh_id = m.add(add_opts(srv.url("/fresh.bin"), dir.path())).unwrap();

    wait_for_state(&m, running_id, |s| *s == DownloadState::Done).await;
    wait_for_state(&m, fresh_id, |s| *s == DownloadState::Done).await;

    let final_snap = m.snapshot();
    let running_row = final_snap.iter().find(|r| r.id == running_id).unwrap();
    let fresh_row = final_snap.iter().find(|r| r.id == fresh_id).unwrap();
    let paused_row = final_snap.iter().find(|r| r.id == user_paused_id).unwrap();
    assert_eq!(
        fs::read(running_row.output_path.as_ref().unwrap()).unwrap(),
        data
    );
    assert_eq!(
        fs::read(fresh_row.output_path.as_ref().unwrap()).unwrap(),
        data
    );
    assert_eq!(paused_row.state, DownloadState::Paused);

    // A later real quit still stops cleanly.
    second_cancel.cancel();
    let _ = m.wait().await;
}
