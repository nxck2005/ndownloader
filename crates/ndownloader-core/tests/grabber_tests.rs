mod common;

use common::{FakeServer, ServerKnob, payload};
use ndownloader_core::grabber::{DuplicateStatus, GrabStatus, LinkGrabber};
use ndownloader_core::manager::{AddOptions, Manager, ManagerOptions};
use ndownloader_core::store::Store;
use ndownloader_core::{DownloadState, RequestSpec};
use std::fs;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn grabber_probes_detects_duplicates_groups_packages_and_starts_downloads() {
    let data = payload(256 * 1024);
    let srv_ok = FakeServer::start_http(ServerKnob::ranged(data.clone())).await;

    let dir = tempfile::tempdir().unwrap();
    let custom_dir = dir.path().join("custom-pkg");
    let existing_file = dir.path().join("already-here.iso");
    fs::write(&existing_file, b"on disk").unwrap();

    let manager =
        Manager::new(ManagerOptions::with_store(Store::open_in_memory().unwrap())).unwrap();
    // Seed one URL already in the download queue to test InQueue duplicate detection.
    let queued_url = srv_ok.url("/releases/in-queue.zip");
    let mut seed = AddOptions::new(RequestSpec::new(&queued_url), dir.path().to_path_buf());
    seed.start_paused = true;
    manager.add(seed).unwrap();

    let grabber = LinkGrabber::new(manager.clone());
    let u_new = srv_ok.url("/releases/app-v1.tar.gz");
    let u_disk = srv_ok.url("/releases/already-here.iso");
    let u_offline = "http://127.0.0.1:1/dead.bin".to_string();

    let added = grabber.submit_urls(
        vec![
            u_new.clone(),
            u_new.clone(), // duplicate inside batch ignored
            queued_url.clone(),
            u_disk.clone(),
            u_offline.clone(),
        ],
        dir.path().to_path_buf(),
    );
    assert_eq!(added, 4);

    // Wait for all 4 probes to settle.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let pkgs = grabber.snapshot();
        let any_probing = pkgs
            .iter()
            .flat_map(|p| p.items.iter())
            .any(|i| i.status == GrabStatus::Probing);
        if !any_probing {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let pkgs = grabber.snapshot();
    // The 3 URLs from srv_ok/releases share 1 package; offline URL is in its own package.
    assert_eq!(pkgs.len(), 2);

    let srv_pkg = pkgs
        .iter()
        .find(|p| p.items.iter().any(|i| i.request.url == u_new))
        .unwrap();
    let item_new = srv_pkg
        .items
        .iter()
        .find(|i| i.request.url == u_new)
        .unwrap();
    assert_eq!(item_new.status, GrabStatus::Online);
    assert_eq!(item_new.size, Some(data.len() as u64));
    assert_eq!(item_new.duplicate, DuplicateStatus::None);
    assert!(item_new.selected);

    let item_queued = srv_pkg
        .items
        .iter()
        .find(|i| i.request.url == queued_url)
        .unwrap();
    assert_eq!(item_queued.duplicate, DuplicateStatus::InQueue);
    assert!(!item_queued.selected);

    let item_disk = srv_pkg
        .items
        .iter()
        .find(|i| i.request.url == u_disk)
        .unwrap();
    assert_eq!(item_disk.duplicate, DuplicateStatus::OnDisk);
    assert!(!item_disk.selected);

    let offline_pkg = pkgs
        .iter()
        .find(|p| p.items.iter().any(|i| i.request.url == u_offline))
        .unwrap();
    assert!(matches!(
        offline_pkg.items[0].status,
        GrabStatus::Offline { .. }
    ));

    // Rename & set custom output folder on the online package, clean offline/dups, then start.
    grabber.rename_package(srv_pkg.id, "Release Bundle".into());
    grabber.set_package_dir(srv_pkg.id, custom_dir.clone());
    let cleaned = grabber.remove_offline_and_duplicates();
    assert!(cleaned >= 2); // offline + InQueue removed (OnDisk was cleared when dir moved to custom_dir!)

    // Start only selected online items -> enqueue into Manager and download byte-exact!
    let moved = grabber.start_selected(false).unwrap();
    assert!(moved >= 1);

    let cancel = CancellationToken::new();
    manager.start(cancel.clone());

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(row) = manager
            .snapshot()
            .into_iter()
            .find(|r| r.request.url == u_new)
            && row.state == DownloadState::Done
        {
            assert_eq!(
                row.output_path.as_ref().unwrap().parent().unwrap(),
                custom_dir
            );
            assert_eq!(fs::read(row.output_path.unwrap()).unwrap(), data);
            cancel.cancel();
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("grabbed item did not download to completion");
}
