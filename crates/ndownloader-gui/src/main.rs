//! GPUI desktop application entrypoint for `ndownloader`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod app;
mod browsers;
mod dialogs;
mod downloads_view;
mod format;
mod grabber_view;
mod inspector;
mod ipc_server;
mod settings_view;
mod torrent_backend;
mod torrent_dialogs;
mod torrent_inspector;
mod torrents_view;
mod tray;
mod ui;
mod updater;

use app::AppShell;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    App, AppContext as _, Bounds, Pixels, TaskExt as _, TitlebarOptions, WindowBounds,
    WindowDecorations, WindowOptions, point, px, size,
};
use ipc_server::{IpcShutdownState, start_ipc_server};
use ndownloader_core::client::{ClientOptions, build_client};
use ndownloader_core::file::SpaceReservations;
use ndownloader_core::grabber::LinkGrabber;
use ndownloader_core::manager::{Manager, ManagerOptions};
use ndownloader_core::store::{Store, default_data_dir};
use ndownloader_core::{DownloadId, DownloadState};
use ndownloader_ipc::IpcRequest;
use ndownloader_ipc::transport::{IPC_PATH_ENV, local_endpoint, send_local_request};
use ndownloader_torrent::manager::{
    ProtectedPathsFn, ShutdownMode, TorrentManager, TorrentManagerOptions,
};
use ndownloader_torrent::store::TorrentStore;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use torrent_backend::TorrentBackend;
use tray::{
    SingleInstanceLock, TrayHandle, WINDOWS_OS_SHUTDOWN_BUDGET, install_windows_shutdown_hook,
};
use updater::Updater;

/// Coordinates pausing/flushing both HTTP downloads and BitTorrent sessions
/// during Windows `WM_QUERYENDSESSION`, recovering cleanly if the user cancels
/// shutdown (`WM_ENDSESSION` with `wParam == 0`), and running final app exit
/// cleanup while keeping IPC open in shutting-down mode.
struct ShutdownController {
    manager: Manager,
    torrent_manager: Option<TorrentManager>,
    ipc_state: Arc<IpcShutdownState>,
    runtime: Arc<tokio::runtime::Runtime>,
    /// Serializes OS-shutdown prep, cancel recovery, and final quit so overlapping
    /// calls wait for actual completion instead of racing or returning early.
    op_lock: Mutex<()>,
    /// Join handle for the background quit thread launched from `cx.on_app_quit`
    /// (since GPUI only waits 200 ms for quit futures before returning from `run()`).
    quit_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    state: Mutex<ShutdownState>,
}

struct ShutdownState {
    queue_cancel: CancellationToken,
    paused_by_os_shutdown: Vec<DownloadId>,
    os_shutdown_active: bool,
    final_shutdown_done: bool,
}

impl ShutdownController {
    fn new(
        manager: Manager,
        torrent_manager: Option<TorrentManager>,
        ipc_state: Arc<IpcShutdownState>,
        runtime: Arc<tokio::runtime::Runtime>,
        queue_cancel: CancellationToken,
    ) -> Self {
        Self {
            manager,
            torrent_manager,
            ipc_state,
            runtime,
            op_lock: Mutex::new(()),
            quit_thread: Mutex::new(None),
            state: Mutex::new(ShutdownState {
                queue_cancel,
                paused_by_os_shutdown: Vec::new(),
                os_shutdown_active: false,
                final_shutdown_done: false,
            }),
        }
    }

    fn was_os_shutdown(&self) -> bool {
        self.state
            .lock()
            .expect("shutdown mutex poisoned")
            .os_shutdown_active
    }

    fn prepare_os_shutdown(&self) {
        let _op = self.op_lock.lock().expect("shutdown op mutex poisoned");
        let cancel = {
            let mut st = self.state.lock().expect("shutdown mutex poisoned");
            if st.final_shutdown_done || st.os_shutdown_active {
                return;
            }
            st.paused_by_os_shutdown = self
                .manager
                .snapshot()
                .into_iter()
                .filter(|r| r.state == DownloadState::Running)
                .map(|r| r.id)
                .collect();
            st.os_shutdown_active = true;
            st.queue_cancel.clone()
        };
        // Share ONE fixed ~20 s deadline across HTTP pause/flush AND torrent resume saves.
        let os_deadline = Instant::now() + WINDOWS_OS_SHUTDOWN_BUDGET;
        self.ipc_state.begin_shutdown();
        cancel.cancel();
        let http_rem = os_deadline.saturating_duration_since(Instant::now());
        let _ = self
            .runtime
            .block_on(async { tokio::time::timeout(http_rem, self.manager.wait()).await });
        if let Some(tm) = &self.torrent_manager {
            tm.prepare_os_shutdown(os_deadline);
        }
    }

    fn recover_canceled_os_shutdown(&self) {
        let _op = self.op_lock.lock().expect("shutdown op mutex poisoned");
        let (to_resume, fresh_cancel) = {
            let mut st = self.state.lock().expect("shutdown mutex poisoned");
            if st.final_shutdown_done || !st.os_shutdown_active {
                return;
            }
            let ids = std::mem::take(&mut st.paused_by_os_shutdown);
            let fresh = CancellationToken::new();
            st.queue_cancel = fresh.clone();
            st.os_shutdown_active = false;
            (ids, fresh)
        };
        let states: std::collections::HashMap<DownloadId, DownloadState> = self
            .manager
            .snapshot()
            .into_iter()
            .map(|row| (row.id, row.state))
            .collect();
        for id in to_resume {
            match states.get(&id) {
                Some(DownloadState::Paused) => {
                    let _ = self.manager.resume(id);
                }
                // Non-resumable downloads interrupted by `prepare_os_shutdown`
                // end as `Canceled`; restart them from zero, but never retry `Done`.
                Some(DownloadState::Canceled) => {
                    let _ = self.manager.retry(id);
                }
                _ => {}
            }
        }
        let _guard = self.runtime.enter();
        self.manager.start(fresh_cancel);
        if let Some(tm) = &self.torrent_manager {
            tm.recover_canceled_os_shutdown();
        }
        self.ipc_state.cancel_shutdown();
    }

    /// Starts final shutdown on a joinable OS thread (invoked from `cx.on_app_quit`).
    /// Marks IPC shutting-down synchronously before returning so any relaunch during
    /// teardown immediately records `reopen_on_exit` instead of racing the inbox.
    fn spawn_normal_quit(
        self: &Arc<Self>,
        grabber: LinkGrabber,
        app_cancel: CancellationToken,
    ) -> std::sync::mpsc::Receiver<()> {
        self.ipc_state.begin_shutdown();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mut slot = self
            .quit_thread
            .lock()
            .expect("shutdown quit-thread mutex poisoned");
        if slot.is_none() {
            let ctrl = Arc::clone(self);
            let handle = std::thread::Builder::new()
                .name("ndownloader-quit".into())
                .spawn(move || {
                    ctrl.run_normal_quit_sync(&grabber, &app_cancel);
                    let _ = done_tx.send(());
                })
                .expect("failed to spawn shutdown thread");
            *slot = Some(handle);
        } else {
            let _ = done_tx.send(());
        }
        done_rx
    }

    /// Runs final shutdown synchronously, or joins the in-flight `on_app_quit` thread
    /// so `main()` never releases locks/runtime/IPC before all saves actually finish.
    fn finish_normal_quit(&self, grabber: &LinkGrabber, app_cancel: &CancellationToken) {
        let existing = self
            .quit_thread
            .lock()
            .expect("shutdown quit-thread mutex poisoned")
            .take();
        if let Some(handle) = existing {
            let _ = handle.join();
        }
        self.run_normal_quit_sync(grabber, app_cancel);
    }

    fn run_normal_quit_sync(&self, grabber: &LinkGrabber, app_cancel: &CancellationToken) {
        // Enter IPC shutting-down mode BEFORE saving so any second launch during
        // long torrent saves gets `Accepted` and schedules a clean reopen on exit.
        self.ipc_state.begin_shutdown();
        grabber.cancel_probes();
        let _op = self.op_lock.lock().expect("shutdown op mutex poisoned");
        let (was_os_shutdown, cancel) = {
            let st = self.state.lock().expect("shutdown mutex poisoned");
            if st.final_shutdown_done {
                return;
            }
            (st.os_shutdown_active, st.queue_cancel.clone())
        };
        if !was_os_shutdown {
            cancel.cancel();
            let _ = self.runtime.block_on(self.manager.wait());
        }
        if let Some(tm) = &self.torrent_manager {
            let mode = if was_os_shutdown {
                ShutdownMode::OsShutdown
            } else {
                ShutdownMode::NormalQuit
            };
            tm.shutdown(mode);
        }
        app_cancel.cancel();
        self.state
            .lock()
            .expect("shutdown mutex poisoned")
            .final_shutdown_done = true;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitAction {
    Exit,
    InstallUpdate { reopen: bool },
    ReopenApp,
}

fn decide_exit_action(
    was_os_shutdown: bool,
    auto_update: bool,
    has_ready_update: bool,
    reopen_requested: bool,
) -> ExitAction {
    if was_os_shutdown {
        return ExitAction::Exit;
    }
    if auto_update && has_ready_update {
        return ExitAction::InstallUpdate {
            reopen: reopen_requested,
        };
    }
    if reopen_requested {
        return ExitAction::ReopenApp;
    }
    ExitAction::Exit
}

fn default_window_bounds(cx: &App) -> Bounds<Pixels> {
    Bounds::centered(None, size(px(1280.), px(800.)), cx)
}

fn resolve_ipc_endpoint(data_dir: &std::path::Path) -> PathBuf {
    if let Some(override_path) = std::env::var_os(IPC_PATH_ENV)
        && !override_path.is_empty()
    {
        return PathBuf::from(override_path);
    }
    local_endpoint(data_dir)
}

fn main() {
    let data_dir = default_data_dir();
    let ipc_endpoint = resolve_ipc_endpoint(&data_dir);
    let lock_path = data_dir.join("ndownloader.lock");
    let _instance_lock = match SingleInstanceLock::try_acquire(&lock_path) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            // Focus the already-running instance before exiting.
            let _ = send_local_request(&ipc_endpoint, &IpcRequest::ShowWindow);
            return;
        }
        Err(err) => {
            eprintln!("ndownloader: failed to acquire instance lock: {err}");
            return;
        }
    };

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to start Tokio runtime"),
    );

    let db_path = data_dir.join("ndownloader.sqlite");
    let store = Store::open(&db_path).expect("failed to open SQLite store");
    let settings = store.load_settings().unwrap_or_default();
    if settings.firefox_connected || settings.chromium_connected {
        // The app may have been updated or moved since the browser was set up.
        std::thread::spawn(|| {
            if let Err(err) = browsers::register_and_unpack() {
                eprintln!("ndownloader: {err}");
            }
        });
    }

    let client = build_client(&ClientOptions {
        force_http1: settings.force_http1,
        max_idle_conns_per_host: settings.threads_per_download.saturating_mul(2).max(16),
        ..ClientOptions::default()
    })
    .expect("failed to build HTTP client");

    let space = SpaceReservations::new();

    let mut manager_opts = ManagerOptions::with_store(store.clone());
    manager_opts.max_active = settings.max_active;
    manager_opts.default_threads = settings.threads_per_download;
    manager_opts.max_conns = settings
        .max_active
        .saturating_mul(settings.threads_per_download);
    manager_opts.per_host = settings.threads_per_download;
    manager_opts.global_speed_limit_bps = settings.global_speed_limit_bps;
    manager_opts.client = Some(client);
    manager_opts.space = Some(space.clone());

    let manager = Manager::new(manager_opts).expect("failed to initialize download manager");
    let grabber = LinkGrabber::new(manager.clone());

    // Open `torrents.sqlite` lazily; if it fails to open, keep HTTP working and
    // show a sticky warning banner in the UI.
    let torrent_db_path = data_dir.join("torrents").join("torrents.sqlite");
    let protected_http_paths: ProtectedPathsFn = {
        let http_store = store.clone();
        Arc::new(move || {
            let rows = http_store.load_all().map_err(|e| e.to_string())?;
            let mut paths = HashSet::new();
            for r in rows {
                if let Some(p) = r.final_path {
                    paths.insert(p);
                }
                if let Some(p) = r.part_path {
                    paths.insert(p);
                }
            }
            Ok(paths)
        })
    };
    let (torrent_manager, torrent_init_error) =
        match TorrentStore::open(&torrent_db_path).and_then(|tstore| {
            let mut topts = TorrentManagerOptions::new(tstore, &data_dir, space.clone());
            topts.protected_paths = Some(protected_http_paths);
            TorrentManager::new(topts)
        }) {
            Ok(tm) => (Some(tm), None),
            Err(err) => {
                let msg = format!("Torrents could not start ({err}); HTTP downloads still work.");
                eprintln!("ndownloader: {msg}");
                (None, Some(msg))
            }
        };

    // `app_cancel` cancels the updater on final exit; `ipc_cancel` stays live until
    // saves finish and GPUI exits so a relaunch during teardown always sets `reopen_on_exit`.
    let app_cancel = CancellationToken::new();
    let ipc_cancel = CancellationToken::new();
    let queue_cancel = CancellationToken::new();
    let ipc_state = Arc::new(IpcShutdownState::new());
    let (ipc_inbox, _ipc_guard) = {
        let _guard = runtime.enter();
        manager.start(queue_cancel.clone());
        match start_ipc_server(ipc_endpoint, ipc_cancel.clone(), Arc::clone(&ipc_state)) {
            Ok((inbox, guard)) => (Some(inbox), Some(guard)),
            Err(err) => {
                eprintln!("ndownloader: failed to start local IPC server: {err}");
                (None, None)
            }
        }
    };

    let updater = Updater::for_installed_app(&data_dir, app_cancel.clone());
    let shutdown = Arc::new(ShutdownController::new(
        manager.clone(),
        torrent_manager.clone(),
        Arc::clone(&ipc_state),
        Arc::clone(&runtime),
        queue_cancel,
    ));
    let shutdown_for_os: Arc<dyn Fn() + Send + Sync> = {
        let ctrl = Arc::clone(&shutdown);
        Arc::new(move || ctrl.prepare_os_shutdown())
    };
    let recover_for_os: Arc<dyn Fn() + Send + Sync> = {
        let ctrl = Arc::clone(&shutdown);
        Arc::new(move || ctrl.recover_canceled_os_shutdown())
    };

    let updater_gui = updater.clone();
    let manager_gui = manager.clone();
    let grabber_gui = grabber.clone();
    let grabber_quit = grabber.clone();
    let shutdown_quit = Arc::clone(&shutdown);
    let app_cancel_quit = app_cancel.clone();
    let rt_handle_gui = runtime.handle().clone();
    let store_gui = store.clone();
    let settings_gui = settings.clone();
    let torrent_backend_gui: Option<Arc<dyn TorrentBackend>> = torrent_manager
        .clone()
        .map(|tm| Arc::new(tm) as Arc<dyn TorrentBackend>);
    let mut torrent_err_slot = torrent_init_error;
    let mut ipc_inbox_slot = ipc_inbox;

    gpui_kit::application()
        .with_assets(ui::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            ui::load_fonts(cx);
            ui::apply_theme(settings_gui.theme, cx);

            // Flush HTTP + Torrents on a joinable OS thread before the platform window closes.
            // Mark IPC shutting-down synchronously here; `main()` joins the thread after `run()`
            // returns so GPUI's 200 ms `SHUTDOWN_TIMEOUT` never cuts saving short.
            let s_quit = Arc::clone(&shutdown_quit);
            let g_quit = grabber_quit.clone();
            let c_quit = app_cancel_quit.clone();
            cx.on_app_quit(move |cx| {
                let done_rx = s_quit.spawn_normal_quit(g_quit.clone(), c_quit.clone());
                cx.background_executor().spawn(async move {
                    let _ = done_rx.recv();
                })
            })
            .detach();

            // Spawn the system tray inside the UI event loop so macOS AppKit
            // NSStatusItem initializes on the main thread after NSApplication starts.
            let tray_win = TrayHandle::try_spawn().map(Arc::new);
            let bounds = default_window_bounds(cx);
            let manager_win = manager_gui.clone();
            let grabber_win = grabber_gui.clone();
            let rt_win = rt_handle_gui.clone();
            let store_win = store_gui.clone();
            let settings_win = settings_gui.clone();
            let ipc_win = ipc_inbox_slot.take();
            let updater_win = updater_gui.clone();
            let torrent_backend_win = torrent_backend_gui.clone();
            let torrent_err_win = torrent_err_slot.take();
            let os_shutdown_win = Arc::clone(&shutdown_for_os);
            let os_recover_win = Arc::clone(&recover_for_os);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(960.), px(600.))),
                    window_decorations: Some(WindowDecorations::Client),
                    titlebar: Some(TitlebarOptions {
                        // Centres the macOS window buttons in our taller bar.
                        traffic_light_position: Some(point(px(20.), px(21.))),
                        ..TitleBar::title_bar_options()
                    }),
                    ..TitleBar::window_options()
                },
                cx,
                move |window, cx| {
                    install_windows_shutdown_hook(window, os_shutdown_win, os_recover_win);
                    cx.new(|cx| {
                        let mut shell = AppShell::new(
                            manager_win,
                            grabber_win,
                            Some(rt_win),
                            store_win,
                            settings_win,
                            tray_win,
                            ipc_win,
                            window,
                            cx,
                        );
                        shell.updater = updater_win;
                        shell.attach_torrents(torrent_backend_win, torrent_err_win, cx);
                        shell
                    })
                },
            )
            .detach_and_log_err(cx);
        });

    // Wait for any in-flight `on_app_quit` shutdown thread to finish saving (or run
    // saving now if the event loop exited without firing `on_app_quit`).
    // Keep IPC open until saves complete so `ShowWindow` reliably sets `reopen_on_exit`.
    shutdown.finish_normal_quit(&grabber, &app_cancel);
    let was_os_shutdown = shutdown.was_os_shutdown();
    let auto_update = store.load_settings().is_ok_and(|s| s.auto_update);
    // Release SQLite and libtorrent before stopping IPC and releasing the instance lock.
    drop(shutdown);
    drop(torrent_manager);
    drop(grabber);
    drop(manager);
    drop(store);
    // Stop the IPC listener and drain the Tokio runtime BEFORE taking `reopen_on_exit`,
    // so no in-flight `ShowWindow` connection can reply `Accepted` after the flag is read.
    ipc_cancel.cancel();
    if let Ok(rt) = Arc::try_unwrap(runtime) {
        rt.shutdown_timeout(Duration::from_secs(2));
    }
    drop(_ipc_guard);
    let reopen_requested = ipc_state.take_reopen_on_exit();
    drop(_instance_lock);
    let has_ready_update = updater
        .as_ref()
        .is_some_and(|u| u.ready_version().is_some());
    match decide_exit_action(
        was_os_shutdown,
        auto_update,
        has_ready_update,
        reopen_requested,
    ) {
        ExitAction::Exit => {}
        ExitAction::InstallUpdate { reopen } => {
            let launched = if let Some(updater) = updater {
                if reopen {
                    updater.reopen_after_install();
                }
                updater.install()
            } else {
                false
            };
            if !launched
                && reopen
                && let Ok(exe) = std::env::current_exe()
            {
                let _ = std::process::Command::new(exe).spawn();
            }
        }
        ExitAction::ReopenApp => {
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).spawn();
            }
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use ndownloader_core::RequestSpec;
    use ndownloader_core::manager::AddOptions;
    use ndownloader_ipc::IpcResponse;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    fn unique_test_ipc_endpoint(dir: &std::path::Path, tag: &str) -> PathBuf {
        #[cfg(unix)]
        {
            dir.join(format!("{tag}.sock"))
        }
        #[cfg(windows)]
        {
            use std::sync::atomic::AtomicU64;
            let _ = dir;
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            PathBuf::from(format!(
                r"\\.\pipe\ndownloader-shutdown-test-{}-{n}-{tag}",
                std::process::id()
            ))
        }
    }

    fn start_test_http_server(
        body: Vec<u8>,
        hold_body: Arc<AtomicBool>,
        accept_ranges: bool,
    ) -> (u16, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();

        std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let body = body.clone();
                let hold = Arc::clone(&hold_body);
                let stop_conn = Arc::clone(&stop_bg);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut req_buf = [0u8; 4096];
                    let n = stream.read(&mut req_buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let is_head = first_line.starts_with("HEAD ");
                    let range = if accept_ranges {
                        req.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("range")
                                .then(|| v.trim().strip_prefix("bytes="))?
                        })
                    } else {
                        None
                    };
                    if is_head {
                        let hdr = if accept_ranges {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                        } else {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                        };
                        let _ = stream.write_all(hdr.as_bytes());
                        return;
                    }
                    let (start, end) = match range.and_then(|r| r.split_once('-')) {
                        Some((a, b)) => {
                            let s: usize = a.parse().unwrap_or(0);
                            let e: usize = b.parse().unwrap_or(body.len() - 1).min(body.len() - 1);
                            (s, e)
                        }
                        None => (0, body.len() - 1),
                    };
                    let slice = &body[start..=end];
                    let hdr = if range.is_some() {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            body.len()
                        )
                    } else if accept_ranges {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                            slice.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        )
                    };
                    if stream.write_all(hdr.as_bytes()).is_err() {
                        return;
                    }
                    let half = slice.len() / 2;
                    if stream.write_all(&slice[..half]).is_err() {
                        return;
                    }
                    let _ = stream.flush();
                    while hold.load(Ordering::Relaxed) && !stop_conn.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let _ = stream.write_all(&slice[half..]);
                });
            }
        });
        (port, stop)
    }

    #[test]
    fn shutdown_controller_recovers_after_canceled_os_shutdown_and_keeps_ipc_and_updater_alive() {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..128 * 1024).map(|i| ((i * 29) & 0xff) as u8).collect();
        let hold = Arc::new(AtomicBool::new(true));
        let (port, srv_stop) = start_test_http_server(data.clone(), Arc::clone(&hold), true);

        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
        );
        let store = Store::open_in_memory().unwrap();
        let manager = Manager::new(ManagerOptions::with_store(store)).unwrap();
        let grabber = LinkGrabber::new(manager.clone());
        let app_cancel = CancellationToken::new();
        let queue_cancel = CancellationToken::new();
        let endpoint = unique_test_ipc_endpoint(dir.path(), "http-recover");

        let ipc_state = Arc::new(IpcShutdownState::new());
        let (_inbox, _ipc_guard) = {
            let _guard = runtime.enter();
            manager.start(queue_cancel.clone());
            start_ipc_server(endpoint.clone(), app_cancel.clone(), Arc::clone(&ipc_state)).unwrap()
        };
        let shutdown = ShutdownController::new(
            manager.clone(),
            None,
            ipc_state,
            Arc::clone(&runtime),
            queue_cancel,
        );

        let mut opts1 = AddOptions::new(
            RequestSpec::new(format!("http://127.0.0.1:{port}/one.bin")),
            dir.path().to_path_buf(),
        );
        opts1.threads = Some(2);
        opts1.chunk_size_override = Some(64 * 1024);
        let id1 = manager.add(opts1).unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(row) = manager.snapshot().into_iter().find(|r| r.id == id1)
                && row.state == DownloadState::Running
                && row.progress.done > 0
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Simulate WM_QUERYENDSESSION: active download pauses cleanly while IPC and app_cancel stay live.
        shutdown.prepare_os_shutdown();
        assert_eq!(
            manager
                .snapshot()
                .into_iter()
                .find(|r| r.id == id1)
                .unwrap()
                .state,
            DownloadState::Paused
        );
        assert!(
            !app_cancel.is_cancelled(),
            "updater/IPC cancellation token must stay active across WM_QUERYENDSESSION"
        );
        assert!(matches!(
            send_local_request(&endpoint, &IpcRequest::Ping { browser: None }),
            Ok(IpcResponse::Pong { .. })
        ));

        // Simulate cancelled Windows shutdown (WM_ENDSESSION with wParam = 0).
        hold.store(false, Ordering::Relaxed);
        shutdown.recover_canceled_os_shutdown();

        let mut opts2 = AddOptions::new(
            RequestSpec::new(format!("http://127.0.0.1:{port}/two.bin")),
            dir.path().to_path_buf(),
        );
        opts2.threads = Some(2);
        opts2.chunk_size_override = Some(64 * 1024);
        let id2 = manager.add(opts2).unwrap();

        let done_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < done_deadline {
            let snap = manager.snapshot();
            let d1 = snap.iter().find(|r| r.id == id1).unwrap().state == DownloadState::Done;
            let d2 = snap.iter().find(|r| r.id == id2).unwrap().state == DownloadState::Done;
            if d1 && d2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let snap = manager.snapshot();
        assert_eq!(
            snap.iter().find(|r| r.id == id1).unwrap().state,
            DownloadState::Done
        );
        assert_eq!(
            snap.iter().find(|r| r.id == id2).unwrap().state,
            DownloadState::Done
        );
        assert_eq!(
            std::fs::read(
                snap.iter()
                    .find(|r| r.id == id1)
                    .unwrap()
                    .output_path
                    .as_ref()
                    .unwrap()
            )
            .unwrap(),
            data
        );
        assert_eq!(
            std::fs::read(
                snap.iter()
                    .find(|r| r.id == id2)
                    .unwrap()
                    .output_path
                    .as_ref()
                    .unwrap()
            )
            .unwrap(),
            data
        );
        assert!(matches!(
            send_local_request(&endpoint, &IpcRequest::Ping { browser: None }),
            Ok(IpcResponse::Pong { .. })
        ));

        // Reset flag allows a subsequent OS shutdown or normal quit to save cleanly.
        shutdown.prepare_os_shutdown();
        assert!(shutdown.state.lock().unwrap().os_shutdown_active);
        shutdown.recover_canceled_os_shutdown();
        assert!(!shutdown.state.lock().unwrap().os_shutdown_active);

        shutdown.finish_normal_quit(&grabber, &app_cancel);
        assert!(app_cancel.is_cancelled());
        srv_stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn shutdown_controller_retries_non_resumable_download_after_canceled_shutdown_without_retrying_done()
     {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..96 * 1024)
            .map(|i| ((i * 31 + 7) & 0xff) as u8)
            .collect();
        let hold_nr = Arc::new(AtomicBool::new(true));
        let hold_done = Arc::new(AtomicBool::new(false));
        let (nr_port, nr_stop) = start_test_http_server(data.clone(), Arc::clone(&hold_nr), false);
        let (done_port, done_stop) =
            start_test_http_server(data.clone(), Arc::clone(&hold_done), false);

        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
        );
        let store = Store::open_in_memory().unwrap();
        let manager = Manager::new(ManagerOptions::with_store(store)).unwrap();
        let grabber = LinkGrabber::new(manager.clone());
        let app_cancel = CancellationToken::new();
        let queue_cancel = CancellationToken::new();
        {
            let _guard = runtime.enter();
            manager.start(queue_cancel.clone());
        }
        let shutdown = ShutdownController::new(
            manager.clone(),
            None,
            Arc::new(IpcShutdownState::new()),
            Arc::clone(&runtime),
            queue_cancel,
        );

        // First finish one download so we can verify recovery never retries a Done row.
        let done_id = manager
            .add(AddOptions::new(
                RequestSpec::new(format!("http://127.0.0.1:{done_port}/already-done.bin")),
                dir.path().to_path_buf(),
            ))
            .unwrap();
        let done_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < done_deadline {
            if manager
                .snapshot()
                .into_iter()
                .find(|r| r.id == done_id)
                .is_some_and(|r| r.state == DownloadState::Done)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let done_path_before = manager
            .snapshot()
            .into_iter()
            .find(|r| r.id == done_id)
            .unwrap()
            .output_path
            .unwrap();

        // Start a non-resumable download and wait until bytes are streaming.
        let nr_id = manager
            .add(AddOptions::new(
                RequestSpec::new(format!("http://127.0.0.1:{nr_port}/no-ranges.bin")),
                dir.path().to_path_buf(),
            ))
            .unwrap();
        let stream_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < stream_deadline {
            if let Some(row) = manager.snapshot().into_iter().find(|r| r.id == nr_id)
                && row.state == DownloadState::Running
                && row.progress.done > 0
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Simulate WM_QUERYENDSESSION: non-resumable download becomes Canceled.
        shutdown.prepare_os_shutdown();
        // Also simulate a row that finished right as prepare_os_shutdown snapshotted it.
        shutdown
            .state
            .lock()
            .unwrap()
            .paused_by_os_shutdown
            .push(done_id);
        assert_eq!(
            manager
                .snapshot()
                .into_iter()
                .find(|r| r.id == nr_id)
                .unwrap()
                .state,
            DownloadState::Canceled
        );

        // Simulate WM_ENDSESSION (wParam = 0): non-resumable download must retry and finish,
        // while the Done row must NOT be retried or forked.
        hold_nr.store(false, Ordering::Relaxed);
        shutdown.recover_canceled_os_shutdown();

        let finish_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < finish_deadline {
            if manager
                .snapshot()
                .into_iter()
                .find(|r| r.id == nr_id)
                .is_some_and(|r| r.state == DownloadState::Done)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let snap = manager.snapshot();
        let nr_row = snap.iter().find(|r| r.id == nr_id).unwrap();
        let done_row = snap.iter().find(|r| r.id == done_id).unwrap();
        assert_eq!(nr_row.state, DownloadState::Done);
        assert_eq!(
            std::fs::read(nr_row.output_path.as_ref().unwrap()).unwrap(),
            data
        );
        assert_eq!(done_row.state, DownloadState::Done);
        assert_eq!(done_row.output_path.as_ref(), Some(&done_path_before));
        assert!(
            !dir.path().join("already-done (1).bin").exists(),
            "recovery must never retry a Done download"
        );

        shutdown.finish_normal_quit(&grabber, &app_cancel);
        nr_stop.store(true, Ordering::Relaxed);
        done_stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn shutdown_controller_shared_budget_recovers_http_and_real_libtorrent_together() {
        use ndownloader_torrent::TorrentFormat;
        use ndownloader_torrent::create_torrent_bytes;
        use ndownloader_torrent::manager::{AddTorrentRequest, TorrentState};

        let dir = tempfile::tempdir().unwrap();
        let http_data: Vec<u8> = (0..128 * 1024)
            .map(|i| ((i * 19 + 3) & 0xff) as u8)
            .collect();
        let hold = Arc::new(AtomicBool::new(true));
        let (http_port, srv_stop) =
            start_test_http_server(http_data.clone(), Arc::clone(&hold), true);

        // Prepare a real loopback torrent seeder + leecher.
        let seed_dir = dir.path().join("seed");
        let torrent_dl_dir = dir.path().join("torrent_dl");
        std::fs::create_dir_all(&seed_dir).unwrap();
        std::fs::create_dir_all(&torrent_dl_dir).unwrap();
        let torrent_payload: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|i| ((i * 37 + 11) & 0xff) as u8)
            .collect();
        std::fs::write(seed_dir.join("combo.bin"), &torrent_payload).unwrap();
        let torrent_bytes = create_torrent_bytes(
            &seed_dir.join("combo.bin"),
            32 * 1024,
            TorrentFormat::V1Only,
            false,
        )
        .unwrap();

        let seeder_store = TorrentStore::open(&dir.path().join("seeder/torrents.sqlite")).unwrap();
        let seeder = TorrentManager::new(TorrentManagerOptions::loopback(
            seeder_store,
            dir.path().join("seeder/previews"),
            SpaceReservations::new(),
        ))
        .unwrap();
        let mut sreq = AddTorrentRequest::new(torrent_bytes.clone(), &seed_dir);
        sreq.max_ratio = Some(10.0);
        let sid = seeder.add_torrent_bytes(sreq).unwrap();
        let seed_wait = Instant::now() + Duration::from_secs(15);
        while Instant::now() < seed_wait {
            seeder.refresh_now();
            if seeder
                .snapshot()
                .iter()
                .any(|r| r.id == sid && r.ready_to_open)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        let space = SpaceReservations::new();
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
        );
        let http_store = Store::open_in_memory().unwrap();
        let mut http_opts = ManagerOptions::with_store(http_store);
        http_opts.space = Some(space.clone());
        let http_manager = Manager::new(http_opts).unwrap();
        let grabber = LinkGrabber::new(http_manager.clone());

        let leech_db = dir.path().join("leecher/torrents.sqlite");
        let leech_store = TorrentStore::open(&leech_db).unwrap();
        let torrent_manager = TorrentManager::new(TorrentManagerOptions::loopback(
            leech_store.clone(),
            dir.path().join("leecher/previews"),
            space,
        ))
        .unwrap();

        let app_cancel = CancellationToken::new();
        let queue_cancel = CancellationToken::new();
        let ipc_state = Arc::new(IpcShutdownState::new());
        let endpoint = unique_test_ipc_endpoint(dir.path(), "http-recover");
        let (_inbox, _ipc_guard) = {
            let _g = runtime.enter();
            http_manager.start(queue_cancel.clone());
            start_ipc_server(endpoint.clone(), app_cancel.clone(), Arc::clone(&ipc_state)).unwrap()
        };

        let shutdown = ShutdownController::new(
            http_manager.clone(),
            Some(torrent_manager.clone()),
            Arc::clone(&ipc_state),
            Arc::clone(&runtime),
            queue_cancel,
        );

        // Start BOTH an HTTP download and a throttled torrent download.
        let mut h_opts = AddOptions::new(
            RequestSpec::new(format!("http://127.0.0.1:{http_port}/combo_http.bin")),
            dir.path().to_path_buf(),
        );
        h_opts.threads = Some(2);
        h_opts.chunk_size_override = Some(64 * 1024);
        let hid = http_manager.add(h_opts).unwrap();

        let tid = torrent_manager
            .add_torrent_bytes(AddTorrentRequest::new(torrent_bytes, &torrent_dl_dir))
            .unwrap();
        torrent_manager
            .set_torrent_rate_limits(tid, 256 * 1024, 0)
            .unwrap();
        torrent_manager
            .connect_peer(tid, "127.0.0.1", seeder.listen_port())
            .unwrap();

        let mid_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < mid_deadline {
            torrent_manager.refresh_now();
            let http_moving = http_manager
                .snapshot()
                .iter()
                .any(|r| r.id == hid && r.state == DownloadState::Running && r.progress.done > 0);
            let torrent_moving = torrent_manager.snapshot().iter().any(|r| {
                r.id == tid
                    && r.total_done >= 128 * 1024
                    && r.total_done < torrent_payload.len() as u64
            });
            if http_moving && torrent_moving {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        // Simulate Windows WM_QUERYENDSESSION sharing one 20 s deadline across HTTP + Torrents.
        let t0 = Instant::now();
        shutdown.prepare_os_shutdown();
        assert!(
            t0.elapsed() < WINDOWS_OS_SHUTDOWN_BUDGET,
            "combined HTTP+torrent prepare_os_shutdown must finish within shared 20 s budget"
        );
        assert_eq!(
            http_manager
                .snapshot()
                .iter()
                .find(|r| r.id == hid)
                .unwrap()
                .state,
            DownloadState::Paused
        );
        assert!(torrent_manager.is_session_active());
        assert!(leech_store.load_resume_data(tid).unwrap().is_some());
        assert!(ipc_state.is_shutting_down());

        // Simulate cancelled Windows shutdown (WM_ENDSESSION wParam = 0): both recover and finish!
        hold.store(false, Ordering::Relaxed);
        shutdown.recover_canceled_os_shutdown();
        assert!(!ipc_state.is_shutting_down());
        torrent_manager.set_torrent_rate_limits(tid, 0, 0).unwrap();
        torrent_manager
            .connect_peer(tid, "127.0.0.1", seeder.listen_port())
            .unwrap();

        let finish_deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < finish_deadline {
            torrent_manager.refresh_now();
            let http_done = http_manager
                .snapshot()
                .iter()
                .any(|r| r.id == hid && r.state == DownloadState::Done);
            let torrent_done = torrent_manager.snapshot().iter().any(|r| {
                r.id == tid
                    && r.ready_to_open
                    && r.total_done == torrent_payload.len() as u64
                    && matches!(r.state, TorrentState::Seeding | TorrentState::Completed)
            });
            if http_done && torrent_done {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }

        let http_row = http_manager
            .snapshot()
            .into_iter()
            .find(|r| r.id == hid)
            .unwrap();
        assert_eq!(http_row.state, DownloadState::Done);
        assert_eq!(
            std::fs::read(http_row.output_path.unwrap()).unwrap(),
            http_data
        );
        assert_eq!(
            std::fs::read(torrent_dl_dir.join("combo.bin")).unwrap(),
            torrent_payload
        );

        shutdown.finish_normal_quit(&grabber, &app_cancel);
        assert!(app_cancel.is_cancelled());
        seeder.shutdown(ShutdownMode::NormalQuit);
        srv_stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn exit_action_and_normal_quit_thread_join_behave_correctly() {
        assert_eq!(decide_exit_action(true, true, true, true), ExitAction::Exit);
        assert_eq!(
            decide_exit_action(false, true, true, false),
            ExitAction::InstallUpdate { reopen: false }
        );
        assert_eq!(
            decide_exit_action(false, true, true, true),
            ExitAction::InstallUpdate { reopen: true }
        );
        assert_eq!(
            decide_exit_action(false, false, true, true),
            ExitAction::ReopenApp
        );
        assert_eq!(
            decide_exit_action(false, true, false, true),
            ExitAction::ReopenApp
        );
        assert_eq!(
            decide_exit_action(false, true, false, false),
            ExitAction::Exit
        );

        let runtime = Arc::new(tokio::runtime::Runtime::new().unwrap());
        let store = Store::open_in_memory().unwrap();
        let manager = Manager::new(ManagerOptions::with_store(store)).unwrap();
        let grabber = LinkGrabber::new(manager.clone());
        let app_cancel = CancellationToken::new();
        let queue_cancel = CancellationToken::new();
        let ipc_state = Arc::new(IpcShutdownState::new());
        {
            let _g = runtime.enter();
            manager.start(queue_cancel.clone());
        }
        let shutdown = Arc::new(ShutdownController::new(
            manager,
            None,
            Arc::clone(&ipc_state),
            runtime,
            queue_cancel,
        ));
        shutdown.spawn_normal_quit(grabber.clone(), app_cancel.clone());
        shutdown.finish_normal_quit(&grabber, &app_cancel);
        assert!(app_cancel.is_cancelled());
        assert!(ipc_state.is_shutting_down());
        assert!(!shutdown.was_os_shutdown());
    }
}
