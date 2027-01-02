//! Keeps a copy that was installed with the Windows installer up to date.

use ndownloader_core::manager::Manager;
use ndownloader_core::update::{RELEASES_URL, Update, fetch_update, sha256_file};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Clone)]
pub struct Updater {
    dir: PathBuf,
    ready: Arc<Mutex<Option<Update>>>,
    last_check: Option<Instant>,
    reopen: Arc<AtomicBool>,
    cancel: CancellationToken,
}

impl Updater {
    /// `None` for a copy unpacked from an archive, which an installer can't replace.
    pub fn for_installed_app(data_dir: &Path, cancel: CancellationToken) -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        exe.with_file_name("unins000.exe").exists().then(|| Self {
            dir: data_dir.join("updates"),
            ready: Arc::default(),
            last_check: None,
            reopen: Arc::default(),
            cancel,
        })
    }

    /// Looks for a new version when the last look was long enough ago.
    pub fn poll(&mut self, now: Instant, manager: &Manager, runtime: &tokio::runtime::Handle) {
        if self
            .last_check
            .is_some_and(|at| now.saturating_duration_since(at) < CHECK_INTERVAL)
        {
            return;
        }
        self.last_check = Some(now);
        let (manager, dir, ready, cancel) = (
            manager.clone(),
            self.dir.clone(),
            Arc::clone(&self.ready),
            self.cancel.clone(),
        );
        runtime.spawn(async move {
            let current = env!("CARGO_PKG_VERSION");
            match fetch_update(&manager, RELEASES_URL, current, &dir, cancel).await {
                Ok(update) => *ready.lock().expect("update mutex poisoned") = update,
                Err(err) => eprintln!("ndownloader: no update: {err}"),
            }
        });
    }

    pub fn ready_version(&self) -> Option<String> {
        let ready = self.ready.lock().expect("update mutex poisoned");
        ready.as_ref().map(|update| update.version.clone())
    }

    /// Opens the app again after the update, instead of leaving it closed.
    pub fn reopen_after_install(&self) {
        self.reopen.store(true, Ordering::Relaxed);
    }

    /// Re-verifies the checksum and starts the installer. Call this last, after
    /// releasing SQLite, the Tokio runtime, and the single-instance lock.
    /// Returns `true` only if an installer process was actually launched.
    pub fn install(&self) -> bool {
        let Some(update) = self.ready.lock().expect("update mutex poisoned").take() else {
            return false;
        };
        match sha256_file(&update.installer) {
            Ok(found) if found == update.sha256 => {}
            Ok(_) => {
                eprintln!("ndownloader: refusing to start update because its checksum changed");
                let _ = std::fs::remove_file(&update.installer);
                return false;
            }
            Err(err) => {
                eprintln!("ndownloader: could not verify update before starting: {err}");
                return false;
            }
        }
        match Command::new(&update.installer)
            .args(installer_args(self.reopen.load(Ordering::Relaxed)))
            .spawn()
        {
            Ok(_) => true,
            Err(err) => {
                eprintln!("ndownloader: the update did not start: {err}");
                false
            }
        }
    }
}

/// `/update` is ours, see `packaging/windows/ndownloader.iss`.
fn installer_args(reopen: bool) -> [&'static str; 5] {
    let (window, update) = if reopen {
        ("/SILENT", "/update=restart")
    } else {
        ("/VERYSILENT", "/update=quit")
    };
    [
        window,
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/FORCECLOSEAPPLICATIONS",
        update,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_refuses_and_deletes_tampered_installer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("setup.exe");
        std::fs::write(&path, b"tampered binary").unwrap();

        let updater = Updater {
            dir: dir.path().to_path_buf(),
            ready: Arc::new(Mutex::new(Some(Update {
                version: "0.6.0".into(),
                installer: path.clone(),
                sha256: "0".repeat(64),
            }))),
            last_check: None,
            reopen: Arc::default(),
            cancel: CancellationToken::new(),
        };

        assert!(!updater.install());
        assert!(!path.exists(), "tampered installer should be removed");
        assert!(updater.ready_version().is_none());
    }
}
