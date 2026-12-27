mod common;

use common::{FakeServer, ServerKnob, payload};
use ndownloader_core::CoreError;
use ndownloader_core::manager::{Manager, ManagerOptions};
use ndownloader_core::store::Store;
use ndownloader_core::update::{fetch_update, sha256_file};
use sha2::{Digest, Sha256};
use std::fs;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const FILES: &str = "/releases/download/v0.6.0";
const INSTALLER: &str = "ndownloader-windows-x86_64-setup.exe";

#[tokio::test]
async fn update_is_downloaded_once_checked_and_cleared_when_out_of_date() {
    let data = payload(300 * 1024);
    let sha256: String = Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let sums = format!("{}  other.zip\n{sha256}  {INSTALLER}\n", "1".repeat(64));

    let mut knob = ServerKnob::ranged(b"not the installer".to_vec());
    knob.redirect_from = Some("/releases/latest".into());
    knob.redirect_to = Some("/releases/tag/v0.6.0".into());
    knob.files = [
        (format!("{FILES}/SHA256SUMS.txt"), sums.into_bytes()),
        (format!("{FILES}/{INSTALLER}"), data.clone()),
    ]
    .into();
    let srv = FakeServer::start_http(knob).await;
    let releases = srv.url("/releases");

    let options = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    let manager = Manager::new(options).unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("updates");

    let update = fetch_update(&manager, &releases, "0.5.1", &dir, CancellationToken::new())
        .await
        .unwrap()
        .expect("0.6.0 is newer");
    assert_eq!(update.version, "0.6.0");
    assert_eq!(update.sha256, sha256);
    assert_eq!(sha256_file(&update.installer).unwrap(), sha256);
    assert_eq!(fs::read(&update.installer).unwrap(), data);
    assert!(
        manager.snapshot().is_empty(),
        "it is not one of the user's downloads"
    );

    // The next check finds the file already there, or it would get the wrong one.
    let installer_path = format!("{FILES}/{INSTALLER}");
    srv.state.lock().unwrap().files.remove(&installer_path);
    let again = fetch_update(&manager, &releases, "0.5.1", &dir, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(again, Some(update));

    // A captive portal / non-tag 200 on `/releases/latest` must fail without
    // deleting the already-downloaded update in `dir`.
    {
        let mut st = srv.state.lock().unwrap();
        st.redirect_from = None;
        st.redirect_to = None;
    }
    let portal = fetch_update(&manager, &releases, "0.5.1", &dir, CancellationToken::new()).await;
    assert!(
        portal.is_err(),
        "non-tag response should error instead of treating app as up to date"
    );
    assert!(
        dir.join(INSTALLER).exists(),
        "captive portal must not delete an already-verified installer"
    );

    // Restore redirect: once 0.6.0 is running there is nothing newer, and the installer goes away.
    {
        let mut st = srv.state.lock().unwrap();
        st.redirect_from = Some("/releases/latest".into());
        st.redirect_to = Some("/releases/tag/v0.6.0".into());
    }
    let none = fetch_update(&manager, &releases, "0.6.0", &dir, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(none, None);
    assert!(!dir.exists());

    // A file that is not the published one is never offered.
    let bad = fetch_update(&manager, &releases, "0.5.1", &dir, CancellationToken::new()).await;
    assert!(bad.is_err());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[tokio::test]
async fn update_respects_cancel_and_global_speed_limit() {
    let data = payload(64 * 1024);
    let sha256: String = Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let sums = format!("{sha256}  {INSTALLER}\n");

    let mut knob = ServerKnob::ranged(b"fallback".to_vec());
    knob.redirect_from = Some("/releases/latest".into());
    knob.redirect_to = Some("/releases/tag/v0.6.0".into());
    knob.files = [
        (format!("{FILES}/SHA256SUMS.txt"), sums.into_bytes()),
        (format!("{FILES}/{INSTALLER}"), data.clone()),
    ]
    .into();
    let srv = FakeServer::start_http(knob).await;
    let releases = srv.url("/releases");

    // 1. Cancellation stops an in-flight check quickly.
    srv.state.lock().unwrap().probe_delay = Duration::from_secs(5);
    let mut opts = ManagerOptions::with_store(Store::open_in_memory().unwrap());
    opts.global_speed_limit_bps = 128 * 1024; // 128 KiB/s -> 64 KiB takes ~0.5s
    let manager = Manager::new(opts).unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("updates");

    let cancel = CancellationToken::new();
    let cancel_soon = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_soon.cancel();
    });
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        fetch_update(&manager, &releases, "0.5.1", &dir, cancel),
    )
    .await
    .expect("cancel did not stop fetch_update")
    .unwrap_err();
    assert!(matches!(err, CoreError::Canceled), "got {err:?}");

    // 2. Global speed limit throttles the installer download.
    srv.state.lock().unwrap().probe_delay = Duration::ZERO;
    let start = Instant::now();
    let update = fetch_update(&manager, &releases, "0.5.1", &dir, CancellationToken::new())
        .await
        .unwrap()
        .expect("update expected");
    assert_eq!(fs::read(&update.installer).unwrap(), data);
    assert!(
        start.elapsed() >= Duration::from_millis(250),
        "update download ignored global speed limit (elapsed {:?})",
        start.elapsed()
    );
}
