mod common;

use common::{FakeServer, ServerKnob, payload};
use ndownloader_core::manager::{Manager, ManagerOptions};
use ndownloader_core::store::Store;
use ndownloader_core::update::fetch_update;
use sha2::{Digest, Sha256};
use std::fs;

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

    let update = fetch_update(&manager, &releases, "0.5.1", &dir)
        .await
        .unwrap()
        .expect("0.6.0 is newer");
    assert_eq!(update.version, "0.6.0");
    assert_eq!(fs::read(&update.installer).unwrap(), data);
    assert!(
        manager.snapshot().is_empty(),
        "it is not one of the user's downloads"
    );

    // The next check finds the file already there, or it would get the wrong one.
    let installer_path = format!("{FILES}/{INSTALLER}");
    srv.state.lock().unwrap().files.remove(&installer_path);
    let again = fetch_update(&manager, &releases, "0.5.1", &dir)
        .await
        .unwrap();
    assert_eq!(again, Some(update));

    // Once 0.6.0 is running there is nothing newer, and the installer goes away.
    let none = fetch_update(&manager, &releases, "0.6.0", &dir)
        .await
        .unwrap();
    assert_eq!(none, None);
    assert!(!dir.exists());

    // A file that is not the published one is never offered.
    let bad = fetch_update(&manager, &releases, "0.5.1", &dir).await;
    assert!(bad.is_err());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}
