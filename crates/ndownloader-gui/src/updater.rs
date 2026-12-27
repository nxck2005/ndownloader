//! Keeps a copy that was installed with the Windows installer up to date.

use ndownloader_core::manager::Manager;
use ndownloader_core::update::{RELEASES_URL, Update, fetch_update};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Clone)]
pub struct Updater {
    dir: PathBuf,
    ready: Arc<Mutex<Option<Update>>>,
    last_check: Option<Instant>,
    reopen: Arc<AtomicBool>,
}

impl Updater {
    /// `None` for a copy unpacked from an archive, which an installer can't replace.
    pub fn for_installed_app(data_dir: &Path) -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        exe.with_file_name("unins000.exe").exists().then(|| Self {
            dir: data_dir.join("updates"),
            ready: Arc::default(),
            last_check: None,
            reopen: Arc::default(),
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
        let (manager, dir, ready) = (manager.clone(), self.dir.clone(), Arc::clone(&self.ready));
        runtime.spawn(async move {
            let current = env!("CARGO_PKG_VERSION");
            match fetch_update(&manager, RELEASES_URL, current, &dir).await {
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

    /// Starts the installer. Call this last, since it replaces the running program.
    pub fn install(&self) {
        let ready = self.ready.lock().expect("update mutex poisoned").take();
        if let Some(update) = ready
            && let Err(err) = Command::new(&update.installer)
                .args(installer_args(self.reopen.load(Ordering::Relaxed)))
                .spawn()
        {
            eprintln!("ndownloader: the update did not start: {err}");
        }
    }
}

/// `/update` is ours, see `packaging/windows/ndownloader.iss`.
fn installer_args(reopen: bool) -> [&'static str; 4] {
    let (window, update) = if reopen {
        ("/SILENT", "/update=restart")
    } else {
        ("/VERYSILENT", "/update=quit")
    };
    [window, "/SUPPRESSMSGBOXES", "/NORESTART", update]
}
