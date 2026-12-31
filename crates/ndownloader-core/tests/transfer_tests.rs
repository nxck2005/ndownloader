mod common;

use common::{FakeServer, InflightCounter, ServerKnob, payload};
use ndownloader_core::client::{ClientOptions, Limiter, SpeedLimiter, build_client};
use ndownloader_core::filename::part_path;
use ndownloader_core::store::{NewDownloadRecord, Store};
use ndownloader_core::transfer::{Download, DownloadConfig};
use ndownloader_core::{Category, CoreError, DownloadId, RequestSpec};
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn test_config(id: i64, url: String, dir: &std::path::Path) -> DownloadConfig {
    let client = build_client(&ClientOptions::default()).unwrap();
    let mut cfg = DownloadConfig::new(
        DownloadId(id),
        RequestSpec::new(url),
        dir.to_path_buf(),
        client,
    );
    cfg.threads = 8;
    cfg.chunk_size_override = Some(64 * 1024);
    cfg.max_retries = 1;
    cfg.retry_waits = Vec::new();
    cfg
}

#[tokio::test]
async fn parallel_ranged_download_is_byte_exact_and_removes_ndpart() {
    let data = payload(1024 * 1024); // 16 chunks of 64 KiB
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(10);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let d = Download::new(test_config(1, srv.url("/big.bin"), dir.path()));
    d.run(CancellationToken::new()).await.unwrap();

    let (target, final_path, _) = d.info();
    let target = target.unwrap();
    let final_path = final_path.unwrap();
    assert!(target.resumable);
    assert_eq!(target.size, Some(data.len() as u64));
    assert!(!part_path(&final_path).exists());
    assert_eq!(fs::read(&final_path).unwrap(), data);

    let st = srv.state.lock().unwrap();
    assert!(st.max_inflight > 1, "workers did not run in parallel");
    assert!(
        st.served < 17,
        "{} requests for 16 chunks, expected one per connection plus a few splits",
        st.served
    );
}

#[tokio::test]
async fn refused_connections_leave_and_the_rest_finish_the_file() {
    let data = payload(4 * 1024 * 1024); // 64 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(5);
    knob.max_open = 2;
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(1, srv.url("/busy.bin"), dir.path());
    cfg.retry_waits = vec![Duration::from_millis(50); 3];
    let d = Download::new(cfg);
    d.run(CancellationToken::new()).await.unwrap();

    assert_eq!(fs::read(d.info().1.unwrap()).unwrap(), data);
    let st = srv.state.lock().unwrap();
    assert!(st.refused >= 6, "the server never got busy");
    assert!(
        st.refused <= 10,
        "asked a busy server {} times too often",
        st.refused
    );
}

#[tokio::test]
async fn waits_for_a_busy_server_and_tries_again_after_a_stall() {
    let data = payload(1024 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.busy_requests = 1; // asks to come back in 1 s
    knob.hang_after = Some(100 * 1024);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(1, srv.url("/flaky.bin"), dir.path());
    cfg.threads = 1;
    cfg.stall_timeout = Duration::from_millis(300);
    cfg.retry_waits = vec![Duration::from_millis(400); 2];
    let d = Arc::new(Download::new(cfg));
    let run = tokio::spawn({
        let d = Arc::clone(&d);
        async move { d.run(CancellationToken::new()).await }
    });

    let retry_with = |server_busy| {
        let d = Arc::clone(&d);
        async move {
            let seen = async {
                while d.progress_snapshot().retry.map(|r| r.server_busy) != Some(server_busy) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), seen)
                .await
                .expect("the download did not wait to try again");
        }
    };
    retry_with(true).await;
    retry_with(false).await;
    assert_eq!(d.progress_snapshot().completed_chunks, [0]);

    // Pausing works during the wait, and resuming finishes the file.
    d.pause().unwrap();
    assert!(matches!(run.await.unwrap(), Err(CoreError::Paused)));
    srv.state.lock().unwrap().hang_after = None;
    d.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d.info().1.unwrap()).unwrap(), data);
}

#[tokio::test]
async fn single_stream_fallback_and_no_transparent_gzip() {
    let data = payload(256 * 1024);

    // Single-stream fallback
    let srv_single = FakeServer::start_http(ServerKnob::single_stream(data.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let d = Download::new(test_config(1, srv_single.url("/plain.bin"), dir.path()));
    d.run(CancellationToken::new()).await.unwrap();
    let (target, path, _) = d.info();
    assert!(!target.unwrap().resumable);
    assert_eq!(fs::read(path.unwrap()).unwrap(), data);

    // Opportunistic gzip server must never get gzip offered
    let mut gz_knob = ServerKnob::ranged(data.clone());
    gz_knob.gzip_if_offered = true;
    let srv_gz = FakeServer::start_http(gz_knob).await;
    let d_gz = Download::new(test_config(2, srv_gz.url("/maybe-gz.bin"), dir.path()));
    d_gz.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d_gz.info().1.unwrap()).unwrap(), data);
    let st = srv_gz.state.lock().unwrap();
    assert!(st.accept_encodings.iter().all(|ae| ae == "identity"));
}

#[tokio::test]
async fn content_changed_mid_download_fails_loudly() {
    let mut knob = ServerKnob::ranged(payload(1024 * 1024));
    knob.delay = Duration::from_millis(5);
    knob.change_etag_after = 3;
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let d = Download::new(test_config(1, srv.url("/moving.bin"), dir.path()));
    let err = d.run(CancellationToken::new()).await.unwrap_err();
    assert!(
        matches!(err, CoreError::ContentChanged),
        "expected ContentChanged, got {err:?}"
    );
}

#[tokio::test]
async fn resume_after_failure_does_not_double_count_or_refetch_all_chunks() {
    let data = payload(1024 * 1024); // 16 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.fail_from = 5;
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let url = srv.url("/resume.bin");
    let id = store
        .insert_download(&NewDownloadRecord {
            package_id: None,
            category: Category::General,
            request: RequestSpec::new(&url),
            dir: dir.path().to_path_buf(),
            threads: 8,
            chunk_size_override: Some(64 * 1024),
            speed_limit_bps: 0,
        })
        .unwrap();

    let mut cfg = test_config(id.0, url, dir.path());
    cfg.store = Some(store.clone());
    let d = Download::new(cfg);

    assert!(d.run(CancellationToken::new()).await.is_err());
    let first_path = d.info().1.unwrap();
    assert!(part_path(&first_path).exists());
    assert!(!first_path.exists());
    assert!(d.progress_snapshot().done > 0);

    // Heal server and resume the same Download object.
    {
        let mut st = srv.state.lock().unwrap();
        st.fail_from = 0;
        st.served = 0;
    }
    d.run(CancellationToken::new()).await.unwrap();

    assert_eq!(d.info().1.unwrap(), first_path);
    assert!(!part_path(&first_path).exists());
    assert_eq!(fs::read(&first_path).unwrap(), data);
    assert_eq!(d.progress_snapshot().done, data.len() as u64);
    assert!(store.load_completed_chunks(id).unwrap().is_empty());

    let served = srv.state.lock().unwrap().served;
    assert!(
        served < 17,
        "resumed attempt made {served} requests and refetched completed chunks"
    );
}

#[tokio::test]
async fn interrupt_before_any_chunk_completes_persists_state_and_resumes_same_file() {
    let data = payload(512 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_secs(2);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let url = srv.url("/slow.bin");
    let id = store
        .insert_download(&NewDownloadRecord {
            package_id: None,
            category: Category::General,
            request: RequestSpec::new(&url),
            dir: dir.path().to_path_buf(),
            threads: 4,
            chunk_size_override: Some(512 * 1024), // 1 chunk, guaranteed unfinished
            speed_limit_bps: 0,
        })
        .unwrap();

    let mut cfg = test_config(id.0, url, dir.path());
    cfg.chunk_size_override = Some(512 * 1024);
    cfg.store = Some(store.clone());
    let d = Download::new(cfg);

    let cancel = CancellationToken::new();
    let cancel_soon = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        cancel_soon.cancel();
    });

    let err = d.run(cancel).await.unwrap_err();
    assert!(matches!(err, CoreError::Canceled));

    let rec = store.load_download(id).unwrap().unwrap();
    assert!(rec.part_path.as_ref().unwrap().exists());
    assert!(!rec.final_path.as_ref().unwrap().exists());
    let original_final = rec.final_path.unwrap();

    srv.state.lock().unwrap().delay = Duration::ZERO;
    d.run(CancellationToken::new()).await.unwrap();
    assert_eq!(d.info().1.unwrap(), original_final);
    assert_eq!(fs::read(&original_final).unwrap(), data);
}

#[tokio::test]
async fn stall_watchdog_fires_on_parallel_and_single_stream_distinct_from_user_cancel() {
    // Single-stream stall
    let mut single_knob = ServerKnob::single_stream(payload(512 * 1024));
    single_knob.hang_after = Some(8 * 1024);
    let srv_s = FakeServer::start_http(single_knob).await;
    let dir = tempfile::tempdir().unwrap();

    let mut cfg_s = test_config(1, srv_s.url("/hang-single.bin"), dir.path());
    cfg_s.stall_timeout = Duration::from_millis(300);
    let d_s = Download::new(cfg_s);
    let err_s = tokio::time::timeout(Duration::from_secs(5), d_s.run(CancellationToken::new()))
        .await
        .expect("single-stream stall watchdog did not fire")
        .unwrap_err();
    assert!(matches!(err_s, CoreError::Stalled(_)), "got {err_s:?}");

    // Parallel stall
    let mut par_knob = ServerKnob::ranged(payload(512 * 1024));
    par_knob.hang_after = Some(4 * 1024);
    let srv_p = FakeServer::start_http(par_knob).await;
    let mut cfg_p = test_config(2, srv_p.url("/hang-parallel.bin"), dir.path());
    cfg_p.stall_timeout = Duration::from_millis(300);
    let d_p = Download::new(cfg_p);
    let err_p = tokio::time::timeout(Duration::from_secs(5), d_p.run(CancellationToken::new()))
        .await
        .expect("parallel stall watchdog did not fire")
        .unwrap_err();
    assert!(matches!(err_p, CoreError::Stalled(_)), "got {err_p:?}");
    assert!(part_path(&d_p.info().1.unwrap()).exists());

    // User cancel must NOT report Stalled
    let mut slow_knob = ServerKnob::ranged(payload(512 * 1024));
    slow_knob.delay = Duration::from_secs(2);
    let srv_c = FakeServer::start_http(slow_knob).await;
    let mut cfg_c = test_config(3, srv_c.url("/cancel.bin"), dir.path());
    cfg_c.stall_timeout = Duration::from_secs(60);
    let d_c = Download::new(cfg_c);
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel_bg.cancel();
    });
    let err_c = d_c.run(cancel).await.unwrap_err();
    assert!(matches!(err_c, CoreError::Canceled), "got {err_c:?}");
}

#[tokio::test]
async fn pause_unwinds_releases_limiter_resumes_exact_and_refuses_single_stream() {
    let data = payload(1024 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(30);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let limiter = Limiter::new(2, 2);

    let mut cfg1 = test_config(1, srv.url("/first.bin"), dir.path());
    cfg1.threads = 2;
    cfg1.limiter = Some(limiter.clone());
    let d1 = Arc::new(Download::new(cfg1));

    let d1_pauser = Arc::clone(&d1);
    let pause_task = tokio::spawn(async move {
        loop {
            if d1_pauser.info().1.is_some() && d1_pauser.progress_snapshot().done > 0 {
                return d1_pauser.pause();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    let err = d1.run(CancellationToken::new()).await.unwrap_err();
    pause_task.await.unwrap().unwrap();
    assert!(matches!(err, CoreError::Paused), "got {err:?}");

    // Paused download must hold zero limiter tokens: d2 completes with budget=2.
    srv.state.lock().unwrap().delay = Duration::ZERO;
    let mut cfg2 = test_config(2, srv.url("/second.bin"), dir.path());
    cfg2.threads = 2;
    cfg2.limiter = Some(limiter);
    let d2 = Download::new(cfg2);
    tokio::time::timeout(Duration::from_secs(10), d2.run(CancellationToken::new()))
        .await
        .expect("paused download leaked limiter tokens")
        .unwrap();
    assert_eq!(fs::read(d2.info().1.unwrap()).unwrap(), data);

    // Resuming d1 finishes byte-exact into the same file.
    d1.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d1.info().1.unwrap()).unwrap(), data);

    // Single-stream refuses pause without disturbing the transfer.
    let mut single_knob = ServerKnob::single_stream(payload(256 * 1024));
    single_knob.delay = Duration::from_millis(30);
    let srv_single = FakeServer::start_http(single_knob).await;
    let d_single = Arc::new(Download::new(test_config(
        3,
        srv_single.url("/plain.bin"),
        dir.path(),
    )));
    let ds_ref = Arc::clone(&d_single);
    let refuse_task = tokio::spawn(async move {
        loop {
            if ds_ref.info().1.is_some() {
                return ds_ref.pause();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    d_single.run(CancellationToken::new()).await.unwrap();
    assert!(matches!(
        refuse_task.await.unwrap(),
        Err(CoreError::NotResumable)
    ));
}

#[tokio::test]
async fn limiter_caps_per_host_and_global_across_downloads_and_speed_limiter_paces() {
    let data = payload(512 * 1024); // 8 chunks
    let shared = InflightCounter::new();

    let mut k1 = ServerKnob::ranged(data.clone());
    k1.delay = Duration::from_millis(10);
    k1.shared_inflight = Some(Arc::clone(&shared));
    let s1 = FakeServer::start_http(k1).await;

    let mut k2 = ServerKnob::ranged(data.clone());
    k2.delay = Duration::from_millis(10);
    k2.shared_inflight = Some(Arc::clone(&shared));
    let s2 = FakeServer::start_http(k2).await;

    let limiter = Limiter::new(3, 2);
    let dir = tempfile::tempdir().unwrap();

    let mut c1 = test_config(1, s1.url("/a.bin"), dir.path());
    c1.limiter = Some(limiter.clone());
    let mut c2 = test_config(2, s2.url("/b.bin"), dir.path());
    c2.limiter = Some(limiter);

    let d1 = Download::new(c1);
    let d2 = Download::new(c2);
    let (r1, r2) = tokio::join!(
        d1.run(CancellationToken::new()),
        d2.run(CancellationToken::new()),
    );
    r1.unwrap();
    r2.unwrap();
    assert!(shared.peak() <= 3, "global peak {} > 3", shared.peak());
    assert!(s1.state.lock().unwrap().max_inflight <= 2);
    assert!(s2.state.lock().unwrap().max_inflight <= 2);

    // Speed limiter paces a 128 KiB download at 256 KiB/s (~>= 350ms).
    let srv_speed = FakeServer::start_http(ServerKnob::ranged(payload(128 * 1024))).await;
    let mut c_speed = test_config(3, srv_speed.url("/paced.bin"), dir.path());
    c_speed.download_speed = SpeedLimiter::new(256 * 1024);
    let start = Instant::now();
    Download::new(c_speed)
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert!(
        start.elapsed() >= Duration::from_millis(300),
        "expected speed pacing, elapsed {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn long_requests_make_room_for_another_download_from_the_same_host() {
    let mut knob = ServerKnob::ranged(payload(4 * 1024 * 1024)); // 64 chunks
    knob.delay = Duration::from_millis(20);
    let big = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let limiter = Limiter::new(0, 1);
    let mut cfg = test_config(1, big.url("/big.bin"), dir.path());
    cfg.limiter = Some(limiter.clone());
    let first = Arc::new(Download::new(cfg));
    let first_run = tokio::spawn({
        let first = Arc::clone(&first);
        async move { first.run(CancellationToken::new()).await }
    });
    while first.progress_snapshot().completed_chunks.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Eight workers on one slot would only take turns, one request per chunk.
    let working = first.progress_snapshot().arriving_chunks;
    assert_eq!(working.len(), 1, "{working:?}");

    let host = ndownloader_core::client::host_of(&big.url("/"));
    let slot = tokio::time::timeout(
        Duration::from_millis(500),
        limiter.acquire(&host, &CancellationToken::new()),
    )
    .await
    .expect("the running download kept the only slot")
    .unwrap();
    assert!(!first_run.is_finished());
    drop(slot);
    first_run.await.unwrap().unwrap();
}

#[tokio::test]
async fn concurrent_same_name_downloads_reserve_distinct_files_byte_exact() {
    let data_a = payload(512 * 1024);
    let data_b: Vec<u8> = data_a.iter().map(|b| b.wrapping_add(1)).collect();

    let mut ka = ServerKnob::ranged(data_a.clone());
    ka.delay = Duration::from_millis(10);
    let srv_a = FakeServer::start_http(ka).await;

    let mut kb = ServerKnob::ranged(data_b.clone());
    kb.delay = Duration::from_millis(10);
    let srv_b = FakeServer::start_http(kb).await;

    let dir = tempfile::tempdir().unwrap();
    let d1 = Download::new(test_config(1, srv_a.url("/same.bin"), dir.path()));
    let d2 = Download::new(test_config(2, srv_b.url("/same.bin"), dir.path()));

    let (r1, r2) = tokio::join!(
        d1.run(CancellationToken::new()),
        d2.run(CancellationToken::new()),
    );
    r1.unwrap();
    r2.unwrap();

    let p1 = d1.info().1.unwrap();
    let p2 = d2.info().1.unwrap();
    assert_ne!(p1, p2, "concurrent same-name downloads collided on {p1:?}");
    assert_eq!(fs::read(&p1).unwrap(), data_a);
    assert_eq!(fs::read(&p2).unwrap(), data_b);
}

#[tokio::test]
async fn finish_never_overwrites_file_created_mid_download_and_updates_store() {
    let data = payload(512 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(30);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let url = srv.url("/target.bin");
    let id = store
        .insert_download(&NewDownloadRecord {
            package_id: None,
            category: Category::General,
            request: RequestSpec::new(&url),
            dir: dir.path().to_path_buf(),
            threads: 2,
            chunk_size_override: Some(64 * 1024),
            speed_limit_bps: 0,
        })
        .unwrap();

    let mut cfg = test_config(id.0, url, dir.path());
    cfg.threads = 2;
    cfg.store = Some(store.clone());
    let d = Arc::new(Download::new(cfg));

    // Pause mid-transfer so the planned final path exists in meta, then create a user file there.
    let d_pauser = Arc::clone(&d);
    let pauser = tokio::spawn(async move {
        loop {
            if d_pauser.info().1.is_some() && d_pauser.progress_snapshot().done > 0 {
                return d_pauser.pause();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    assert!(matches!(
        d.run(CancellationToken::new()).await,
        Err(CoreError::Paused)
    ));
    pauser.await.unwrap().unwrap();

    let planned = d.info().1.unwrap();
    assert!(!planned.exists());
    fs::write(&planned, b"do not clobber me").unwrap();

    // Resume to completion -> must pick a sibling name, never overwrite `planned`, and update DB.
    srv.state.lock().unwrap().delay = Duration::ZERO;
    d.run(CancellationToken::new()).await.unwrap();

    let actual = d.info().1.unwrap();
    assert_ne!(actual, planned);
    assert_eq!(fs::read(&planned).unwrap(), b"do not clobber me");
    assert_eq!(fs::read(&actual).unwrap(), data);
    assert_eq!(
        store.load_download(id).unwrap().unwrap().final_path,
        Some(actual)
    );
}

#[tokio::test]
async fn resume_succeeds_across_changing_signed_redirect_url_when_validator_matches() {
    let data = payload(1024 * 1024); // 16 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(20);
    knob.redirect_from = Some("/release.iso".into());
    knob.redirect_to = Some("/cdn/release.iso".into());
    knob.rotating_redirect = true;
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let url = srv.url("/release.iso");
    let id = store
        .insert_download(&NewDownloadRecord {
            package_id: None,
            category: Category::General,
            request: RequestSpec::new(&url),
            dir: dir.path().to_path_buf(),
            threads: 4,
            chunk_size_override: Some(64 * 1024),
            speed_limit_bps: 0,
        })
        .unwrap();

    let mut cfg = test_config(id.0, url, dir.path());
    cfg.threads = 4;
    cfg.store = Some(store.clone());
    let d = Arc::new(Download::new(cfg));

    let d_pauser = Arc::clone(&d);
    let pauser = tokio::spawn(async move {
        loop {
            if !d_pauser.progress_snapshot().completed_chunks.is_empty() {
                return d_pauser.pause();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    assert!(matches!(
        d.run(CancellationToken::new()).await,
        Err(CoreError::Paused)
    ));
    pauser.await.unwrap().unwrap();
    let first_resolved = d.info().0.unwrap().resolved_url;

    {
        let mut st = srv.state.lock().unwrap();
        st.delay = Duration::ZERO;
        st.served = 0;
    }
    d.run(CancellationToken::new()).await.unwrap();

    let second_resolved = d.info().0.unwrap().resolved_url;
    assert_ne!(
        first_resolved, second_resolved,
        "expected rotating signed URL on second probe"
    );
    assert_eq!(fs::read(d.info().1.unwrap()).unwrap(), data);
    // 1 redirect + 1 probe + remaining chunks < 18 (full refetch would be >= 18).
    let served = srv.state.lock().unwrap().served;
    assert!(
        served < 18,
        "resumed download across rotating signed URL refetched all chunks ({served} requests)"
    );
}

#[tokio::test]
async fn retrying_single_stream_reuses_original_name_and_leaves_no_orphan_part() {
    let data = payload(128 * 1024);
    let mut knob = ServerKnob::single_stream(data.clone());
    knob.fail_from = 1; // probe succeeds (req 1), GET fails with 500 (req 2)
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(1, srv.url("/stream.bin"), dir.path());
    cfg.max_retries = 0;
    let d = Download::new(cfg);

    assert!(d.run(CancellationToken::new()).await.is_err());
    let expected_final = dir.path().join("stream.bin");
    assert!(part_path(&expected_final).exists());

    // Heal server and retry: must reuse `stream.bin` (not `stream (1).bin`) and leave no orphan `.ndpart`.
    srv.state.lock().unwrap().fail_from = 0;
    d.run(CancellationToken::new()).await.unwrap();

    assert_eq!(d.info().1.unwrap(), expected_final);
    assert_eq!(fs::read(&expected_final).unwrap(), data);
    let entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["stream.bin".to_string()]);
}

#[tokio::test]
async fn weak_etag_downloads_cleanly_and_bad_content_range_and_short_single_stream_fail() {
    let data = payload(256 * 1024);
    let dir = tempfile::tempdir().unwrap();

    // 1. Server with weak ETag + strict If-Range succeeds using Last-Modified (or no If-Range).
    let mut weak_knob = ServerKnob::ranged(data.clone());
    weak_knob.etag = Some("W/\"weak-etag\"".into());
    weak_knob.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    let srv_weak = FakeServer::start_http(weak_knob).await;
    let d_weak = Download::new(test_config(1, srv_weak.url("/weak.bin"), dir.path()));
    d_weak.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d_weak.info().1.unwrap()).unwrap(), data);

    // 2. Mismatched Content-Range start on 206 fails loudly instead of corrupting the file.
    let mut bad_cr_knob = ServerKnob::ranged(data.clone());
    bad_cr_knob.corrupt_content_range_after = 2; // probe + chunk 0 succeed; later chunks have start=0
    let srv_cr = FakeServer::start_http(bad_cr_knob).await;
    let mut cfg_cr = test_config(2, srv_cr.url("/bad-cr.bin"), dir.path());
    cfg_cr.max_retries = 0;
    let d_cr = Download::new(cfg_cr);
    let err_cr = d_cr.run(CancellationToken::new()).await.unwrap_err();
    assert!(
        matches!(err_cr, CoreError::Transfer(_)),
        "expected Transfer error on mismatched Content-Range, got {err_cr:?}"
    );
    assert!(!dir.path().join("bad-cr.bin").exists());

    // 3. Single-stream response shorter than probed Content-Length fails instead of renaming.
    let mut short_knob = ServerKnob::single_stream(data.clone());
    short_knob.truncate_single_stream_get_to = Some(32 * 1024);
    let srv_short = FakeServer::start_http(short_knob).await;
    let d_short = Download::new(test_config(3, srv_short.url("/short.bin"), dir.path()));
    let err_short = d_short.run(CancellationToken::new()).await.unwrap_err();
    assert!(
        matches!(err_short, CoreError::Transfer(_)),
        "expected size mismatch error on truncated single stream, got {err_short:?}"
    );
    assert!(!dir.path().join("short.bin").exists());
}

#[tokio::test]
async fn pause_during_probe_cancels_probe_and_returns_paused() {
    let mut knob = ServerKnob::ranged(payload(64 * 1024));
    knob.probe_delay = Duration::from_secs(5);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let d = Arc::new(Download::new(test_config(
        1,
        srv.url("/slow-probe.bin"),
        dir.path(),
    )));

    let d_pauser = Arc::clone(&d);
    let pauser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        d_pauser.pause()
    });

    let err = tokio::time::timeout(Duration::from_secs(2), d.run(CancellationToken::new()))
        .await
        .expect("pause during probe did not cancel quickly")
        .unwrap_err();
    pauser.await.unwrap().unwrap();
    assert!(matches!(err, CoreError::Paused), "got {err:?}");
}

#[tokio::test]
async fn stall_watchdog_ignores_limiter_wait_time() {
    let data = payload(128 * 1024);
    let srv_cdn = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;
    let mut redir = ServerKnob::ranged(Vec::new());
    redir.redirect_from = Some("/go".into());
    redir.redirect_to = Some(srv_cdn.url("/actual.bin"));
    let srv_origin = FakeServer::start_http(redir).await;

    let dir = tempfile::tempdir().unwrap();
    let per_host_limiter = Limiter::new(0, 1);
    let cdn_host = format!("127.0.0.1:{}", srv_cdn.addr.port());
    let bg_cancel = CancellationToken::new();

    // Hold the sole slot on `srv_cdn` for 450ms (3x stall_timeout).
    // Probe hits `srv_origin` (different port -> succeeds immediately), then
    // workers wait on `srv_cdn`'s per-host limiter slot for 450ms without stalling.
    let held = per_host_limiter
        .acquire(&cdn_host, &bg_cancel)
        .await
        .unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(450)).await;
        drop(held);
    });

    let mut cfg = test_config(1, srv_origin.url("/go"), dir.path());
    cfg.threads = 2;
    cfg.limiter = Some(per_host_limiter);
    cfg.stall_timeout = Duration::from_millis(150);
    let d = Download::new(cfg);

    let start = Instant::now();
    d.run(CancellationToken::new())
        .await
        .expect("stall watchdog falsely fired while waiting for limiter slot");
    assert!(start.elapsed() >= Duration::from_millis(400));
    assert_eq!(fs::read(d.info().1.unwrap()).unwrap(), data);
}

#[tokio::test]
async fn cookies_and_auth_are_not_sent_to_different_origin_after_redirect() {
    let data = payload(256 * 1024);
    let srv_cdn = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;
    let srv_cdn_single = FakeServer::start_http(ServerKnob::single_stream(data.clone())).await;

    let mut redir_ranged = ServerKnob::ranged(Vec::new());
    redir_ranged.redirect_from = Some("/private.bin".into());
    redir_ranged.redirect_to = Some(srv_cdn.url("/public.bin"));
    let srv_origin = FakeServer::start_http(redir_ranged).await;

    let mut redir_single = ServerKnob::ranged(Vec::new());
    redir_single.redirect_from = Some("/private-single.bin".into());
    redir_single.redirect_to = Some(srv_cdn_single.url("/public-single.bin"));
    let srv_origin_single = FakeServer::start_http(redir_single).await;

    let dir = tempfile::tempdir().unwrap();

    // Ranged cross-origin redirect
    let mut spec = RequestSpec::new(srv_origin.url("/private.bin"));
    spec.cookies = Some("session=supersecret".into());
    spec.referer = Some("https://app.example/dl".into());
    spec.user_agent = Some("ndownloader-test/1.0".into());
    spec.headers
        .push(("Authorization".into(), "Bearer tok123".into()));
    spec.headers
        .push(("X-Api-Key".into(), "apikey-secret".into()));

    let mut cfg = test_config(1, spec.url.clone(), dir.path());
    cfg.request = spec;
    let d = Download::new(cfg);
    d.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d.info().1.unwrap()).unwrap(), data);

    // Origin received cookies & Authorization on initial request.
    {
        let origin_hdrs = &srv_origin.state.lock().unwrap().all_headers;
        assert!(
            origin_hdrs[0]
                .iter()
                .any(|(k, v)| k == "cookie" && v == "session=supersecret")
        );
        assert!(
            origin_hdrs[0]
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer tok123")
        );
    }

    // Different-origin CDN must NEVER receive cookie, authorization, or x-api-key on any worker request!
    {
        let cdn_hdrs = &srv_cdn.state.lock().unwrap().all_headers;
        assert!(
            cdn_hdrs.len() >= 2,
            "expected probe + worker requests on CDN"
        );
        for (idx, req_hdrs) in cdn_hdrs.iter().enumerate() {
            assert!(
                !req_hdrs.iter().any(|(k, _)| k == "cookie"),
                "CDN request #{idx} leaked Cookie header: {req_hdrs:?}"
            );
            assert!(
                !req_hdrs.iter().any(|(k, _)| k == "authorization"),
                "CDN request #{idx} leaked Authorization header: {req_hdrs:?}"
            );
            if idx > 0 {
                // Worker requests must also strip custom sensitive headers like X-Api-Key.
                assert!(
                    !req_hdrs.iter().any(|(k, _)| k == "x-api-key"),
                    "CDN worker request #{idx} leaked X-Api-Key header: {req_hdrs:?}"
                );
            }
        }
    }

    // Single-stream cross-origin redirect must also omit credentials.
    let mut spec2 = RequestSpec::new(srv_origin_single.url("/private-single.bin"));
    spec2.cookies = Some("session=single-secret".into());
    spec2
        .headers
        .push(("Authorization".into(), "Bearer single-tok".into()));
    let mut cfg2 = test_config(2, spec2.url.clone(), dir.path());
    cfg2.request = spec2;
    let d2 = Download::new(cfg2);
    d2.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d2.info().1.unwrap()).unwrap(), data);
    for req_hdrs in &srv_cdn_single.state.lock().unwrap().all_headers {
        assert!(!req_hdrs.iter().any(|(k, _)| k == "cookie"));
        assert!(!req_hdrs.iter().any(|(k, _)| k == "authorization"));
    }
}

#[tokio::test]
async fn pause_during_probe_of_resumed_download_preserves_done_bytes() {
    let data = payload(1024 * 1024); // 16 chunks
    let mut knob = ServerKnob::ranged(data.clone());
    knob.delay = Duration::from_millis(25);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let url = srv.url("/probe-progress.bin");
    let id = store
        .insert_download(&NewDownloadRecord {
            package_id: None,
            category: Category::General,
            request: RequestSpec::new(&url),
            dir: dir.path().to_path_buf(),
            threads: 2,
            chunk_size_override: Some(64 * 1024),
            speed_limit_bps: 0,
        })
        .unwrap();

    let mut cfg = test_config(id.0, url, dir.path());
    cfg.threads = 2;
    cfg.store = Some(store.clone());
    let d = Arc::new(Download::new(cfg));

    // Pause partway after at least one chunk is flushed.
    let d_pauser = Arc::clone(&d);
    let pauser = tokio::spawn(async move {
        loop {
            if !d_pauser.progress_snapshot().completed_chunks.is_empty() {
                return d_pauser.pause();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    assert!(matches!(
        d.run(CancellationToken::new()).await,
        Err(CoreError::Paused)
    ));
    pauser.await.unwrap().unwrap();
    let done_before = d.progress_snapshot().done;
    assert!(done_before > 0);

    // Pause during the slow probe on resume -> done bytes must remain unchanged.
    {
        let mut st = srv.state.lock().unwrap();
        st.served = 0;
        st.probe_delay = Duration::from_secs(5);
    }
    let d_pauser2 = Arc::clone(&d);
    let pauser2 = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        d_pauser2.pause()
    });
    let err = tokio::time::timeout(Duration::from_secs(2), d.run(CancellationToken::new()))
        .await
        .expect("pause during resume probe timed out")
        .unwrap_err();
    pauser2.await.unwrap().unwrap();
    assert!(matches!(err, CoreError::Paused));
    assert_eq!(
        d.progress_snapshot().done,
        done_before,
        "done bytes dropped to 0 on pause during resume probe"
    );

    // Resume cleanly to completion -> exact total, no double-counting.
    {
        let mut st = srv.state.lock().unwrap();
        st.probe_delay = Duration::ZERO;
        st.delay = Duration::ZERO;
    }
    d.run(CancellationToken::new()).await.unwrap();
    assert_eq!(d.progress_snapshot().done, data.len() as u64);
    assert_eq!(fs::read(d.info().1.unwrap()).unwrap(), data);
}

#[tokio::test]
async fn url_login_sent_on_same_origin_percent_decoded_and_not_leaked_cross_origin() {
    let data = payload(256 * 1024);
    let dir = tempfile::tempdir().unwrap();

    // 1. Same-origin ranged download with percent-encoded userinfo (`alice@me:p:ss`).
    // Base64("alice@me:p:ss") == "YWxpY2VAbWU6cDpzcw=="
    let mut ranged_knob = ServerKnob::ranged(data.clone());
    ranged_knob.required_auth = Some("Basic YWxpY2VAbWU6cDpzcw==".into());
    let srv_ranged = FakeServer::start_http(ranged_knob).await;
    let auth_url = format!(
        "http://alice%40me:p%3Ass@127.0.0.1:{}/protected.bin",
        srv_ranged.addr.port()
    );
    let d_ranged = Download::new(test_config(1, auth_url, dir.path()));
    d_ranged.run(CancellationToken::new()).await.unwrap();
    let (target, final_path, _) = d_ranged.info();
    let target = target.unwrap();
    assert!(
        !target.resolved_url.contains("alice") && !target.resolved_url.contains('@'),
        "resolved_url leaked URL login: {}",
        target.resolved_url
    );
    assert_eq!(fs::read(final_path.unwrap()).unwrap(), data);

    // 2. Single-stream download with URL login (`bob:s3cr3t` -> `Ym9iOnMzY3IzdA==`).
    let mut single_knob = ServerKnob::single_stream(data.clone());
    single_knob.required_auth = Some("Basic Ym9iOnMzY3IzdA==".into());
    let srv_single = FakeServer::start_http(single_knob).await;
    let single_url = format!(
        "http://bob:s3cr3t@127.0.0.1:{}/plain-auth.bin",
        srv_single.addr.port()
    );
    let d_single = Download::new(test_config(2, single_url, dir.path()));
    d_single.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d_single.info().1.unwrap()).unwrap(), data);

    // 3. Explicit Authorization header wins over URL login (only that one header is sent).
    let mut explicit_knob = ServerKnob::ranged(data.clone());
    explicit_knob.required_auth = Some("Bearer explicit-token".into());
    let srv_explicit = FakeServer::start_http(explicit_knob).await;
    let mut spec_explicit = RequestSpec::new(format!(
        "http://bob:ignored@127.0.0.1:{}/explicit.bin",
        srv_explicit.addr.port()
    ));
    spec_explicit
        .headers
        .push(("Authorization".into(), "Bearer explicit-token".into()));
    let mut cfg_explicit = test_config(3, spec_explicit.url.clone(), dir.path());
    cfg_explicit.request = spec_explicit;
    let d_explicit = Download::new(cfg_explicit);
    d_explicit.run(CancellationToken::new()).await.unwrap();
    for req_hdrs in &srv_explicit.state.lock().unwrap().all_headers {
        let auth_vals: Vec<&str> = req_hdrs
            .iter()
            .filter(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(auth_vals, vec!["Bearer explicit-token"]);
    }

    // 4. Cross-origin redirect must NOT forward URL login to the other origin.
    // Base64("alice:secret") == "YWxpY2U6c2VjcmV0"
    let srv_cdn = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;
    let mut origin_knob = ServerKnob::ranged(Vec::new());
    origin_knob.required_auth = Some("Basic YWxpY2U6c2VjcmV0".into());
    origin_knob.redirect_from = Some("/go".into());
    origin_knob.redirect_to = Some(srv_cdn.url("/public.bin"));
    let srv_origin = FakeServer::start_http(origin_knob).await;

    let cross_url = format!(
        "http://alice:secret@127.0.0.1:{}/go",
        srv_origin.addr.port()
    );
    let d_cross = Download::new(test_config(4, cross_url, dir.path()));
    d_cross.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d_cross.info().1.unwrap()).unwrap(), data);
    for (idx, req_hdrs) in srv_cdn.state.lock().unwrap().all_headers.iter().enumerate() {
        assert!(
            !req_hdrs.iter().any(|(k, _)| k == "authorization"),
            "cross-origin CDN request #{idx} leaked URL login Authorization: {req_hdrs:?}"
        );
    }
}

#[tokio::test]
async fn truncated_part_file_on_disk_fails_before_rename() {
    let data = payload(256 * 1024); // 4 chunks of 64 KiB
    let srv = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let final_path = dir.path().join("trunc.bin");
    let part = part_path(&final_path);

    // Seed a restored download claiming the final chunk (index 3) is already done,
    // while the .ndpart on disk is empty (0 bytes). After chunks 0..2 are written,
    // `prog.done()` == 256 KiB, but the file on disk is only 192 KiB -> must fail!
    fs::write(&part, b"").unwrap();
    let restored = ndownloader_core::transfer::RestoredState {
        target: Some(ndownloader_core::DownloadTarget {
            resolved_url: srv.url("/trunc.bin"),
            filename: "trunc.bin".into(),
            size: Some(data.len() as u64),
            resumable: true,
            validator: Some("\"v1\"".into()),
        }),
        final_path: Some(final_path.clone()),
        part_path: Some(part.clone()),
        chunk_size: Some(64 * 1024),
        completed_chunks: [3].into_iter().collect(),
        is_done: false,
    };

    let d = Download::with_restored(
        test_config(1, srv.url("/trunc.bin"), dir.path()),
        Some(restored),
    );
    let err = d.run(CancellationToken::new()).await.unwrap_err();
    assert!(
        matches!(err, CoreError::Transfer(ref msg) if msg.contains("file length mismatch on disk")),
        "expected on-disk file length mismatch error, got {err:?}"
    );
    assert!(!final_path.exists(), "truncated file must never be renamed");
    assert!(part.exists());
}

#[tokio::test]
async fn one_hanging_worker_retries_and_finishes_without_stalling_download() {
    let data = payload(1024 * 1024); // 16 chunks of 64 KiB
    let mut knob = ServerKnob::ranged(data.clone());
    knob.hang_after = Some(8 * 1024);
    knob.hang_only_request = Some(2); // only the first ranged request hangs
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(1, srv.url("/one-hang.bin"), dir.path());
    cfg.threads = 4;
    cfg.stall_timeout = Duration::from_millis(600); // per-connection idle timeout = 300ms
    cfg.max_retries = 2;
    let d = Download::new(cfg);

    tokio::time::timeout(Duration::from_secs(5), d.run(CancellationToken::new()))
        .await
        .expect("hung worker stalled the download")
        .expect("download should recover from one dead connection");

    let final_path = d.info().1.unwrap();
    assert_eq!(fs::read(&final_path).unwrap(), data);
    assert_eq!(d.progress_snapshot().done, data.len() as u64);
    assert!(!part_path(&final_path).exists());
}

#[tokio::test]
async fn server_capped_short_206_responses_complete_without_error_backoff() {
    let data = payload(512 * 1024); // 8 chunks of 64 KiB
    let mut knob = ServerKnob::ranged(data.clone());
    knob.max_range_bytes = Some(128 * 1024); // server caps every 206 to 2 chunks
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(1, srv.url("/capped.bin"), dir.path());
    cfg.threads = 2;
    cfg.max_retries = 0; // any error/retry would fail immediately
    let d = Download::new(cfg);

    d.run(CancellationToken::new()).await.unwrap();
    assert_eq!(fs::read(d.info().1.unwrap()).unwrap(), data);
}

#[tokio::test]
async fn connection_cut_every_3mb_still_finishes_with_1mb_adaptive_chunks() {
    // 16 MiB with 1 worker would pick 4 MiB chunks under the old cap and fail
    // when every connection drops after 3 MiB; with the 1 MiB cap each drop
    // saves 3 chunks and the file completes byte-exact.
    let data = payload(16 * 1024 * 1024);
    let mut knob = ServerKnob::ranged(data.clone());
    knob.cut_range_after = Some(3 * 1024 * 1024);
    let srv = FakeServer::start_http(knob).await;

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(1, srv.url("/cut-3mb.bin"), dir.path());
    cfg.threads = 1;
    cfg.chunk_size_override = None;
    cfg.max_retries = 2;
    let d = Download::new(cfg);

    d.run(CancellationToken::new())
        .await
        .expect("download should finish when connections drop after 3 MiB");
    let final_path = d.info().1.unwrap();
    assert_eq!(d.progress_snapshot().chunk_count, 16);
    assert_eq!(fs::read(&final_path).unwrap(), data);
    assert!(!part_path(&final_path).exists());
}

#[tokio::test]
async fn single_stream_multi_buffer_download_is_byte_exact() {
    // 2.5 MiB exercises two full 1 MiB write-buffer flushes plus a 512 KiB tail flush.
    let data = payload(2 * 1024 * 1024 + 512 * 1024);
    let srv = FakeServer::start_http(ServerKnob::single_stream(data.clone())).await;

    let dir = tempfile::tempdir().unwrap();
    let d = Download::new(test_config(1, srv.url("/stream-big.bin"), dir.path()));
    d.run(CancellationToken::new()).await.unwrap();

    let final_path = d.info().1.unwrap();
    assert_eq!(fs::read(&final_path).unwrap(), data);
    assert!(!part_path(&final_path).exists());
}
