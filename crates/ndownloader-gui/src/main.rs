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
mod tray;
mod ui;
mod updater;

use app::AppShell;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    App, AppContext as _, Bounds, Pixels, TaskExt as _, TitlebarOptions, WindowBounds,
    WindowDecorations, WindowOptions, point, px, size,
};
use ipc_server::start_ipc_server;
use ndownloader_core::client::{ClientOptions, build_client};
use ndownloader_core::grabber::LinkGrabber;
use ndownloader_core::manager::{Manager, ManagerOptions};
use ndownloader_core::store::{Store, default_data_dir};
use ndownloader_core::{DownloadId, DownloadState};
use ndownloader_ipc::IpcRequest;
use ndownloader_ipc::transport::{IPC_PATH_ENV, local_endpoint, send_local_request};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use tray::{
    SingleInstanceLock, TrayHandle, WINDOWS_OS_SHUTDOWN_BUDGET, install_windows_shutdown_hook,
};
use updater::Updater;

/// Coordinates pausing/flushing the download queue during Windows
/// `WM_QUERYENDSESSION`, recovering cleanly if the user cancels shutdown
/// (`WM_ENDSESSION` with `wParam == 0`), and running final app exit cleanup.
struct ShutdownController {
    manager: Manager,
    runtime: Arc<tokio::runtime::Runtime>,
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
        runtime: Arc<tokio::runtime::Runtime>,
        queue_cancel: CancellationToken,
    ) -> Self {
        Self {
            manager,
            runtime,
            state: Mutex::new(ShutdownState {
                queue_cancel,
                paused_by_os_shutdown: Vec::new(),
                os_shutdown_active: false,
                final_shutdown_done: false,
            }),
        }
    }

    fn prepare_os_shutdown(&self) {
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
        cancel.cancel();
        let _ = self.runtime.block_on(async {
            tokio::time::timeout(WINDOWS_OS_SHUTDOWN_BUDGET, self.manager.wait()).await
        });
    }

    fn recover_canceled_os_shutdown(&self) {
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
    }

    fn finish_normal_quit(&self, grabber: &LinkGrabber, app_cancel: &CancellationToken) {
        grabber.cancel_probes();
        app_cancel.cancel();
        let cancel = {
            let mut st = self.state.lock().expect("shutdown mutex poisoned");
            if st.final_shutdown_done {
                return;
            }
            st.final_shutdown_done = true;
            if st.os_shutdown_active {
                return;
            }
            st.queue_cancel.clone()
        };
        cancel.cancel();
        let _ = self.runtime.block_on(self.manager.wait());
    }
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

    let mut manager_opts = ManagerOptions::with_store(store.clone());
    manager_opts.max_active = settings.max_active;
    manager_opts.default_threads = settings.threads_per_download;
    manager_opts.max_conns = settings
        .max_active
        .saturating_mul(settings.threads_per_download);
    manager_opts.per_host = settings.threads_per_download;
    manager_opts.global_speed_limit_bps = settings.global_speed_limit_bps;
    manager_opts.client = Some(client);

    let manager = Manager::new(manager_opts).expect("failed to initialize download manager");
    let grabber = LinkGrabber::new(manager.clone());
    // `app_cancel` only fires on final process exit (never during a reversible
    // Windows `WM_QUERYENDSESSION`), so IPC and the updater survive cancelled shutdowns.
    let app_cancel = CancellationToken::new();
    let queue_cancel = CancellationToken::new();
    let (ipc_inbox, _ipc_guard) = {
        let _guard = runtime.enter();
        manager.start(queue_cancel.clone());
        match start_ipc_server(ipc_endpoint, app_cancel.clone()) {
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
    let rt_handle_gui = runtime.handle().clone();
    let store_gui = store.clone();
    let settings_gui = settings.clone();
    let mut ipc_inbox_slot = ipc_inbox;

    gpui_kit::application()
        .with_assets(ui::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            ui::load_fonts(cx);
            ui::apply_theme(settings_gui.theme, cx);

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
                        shell
                    })
                },
            )
            .detach_and_log_err(cx);
        });

    // Clean shutdown: drop IPC socket, stop grabber probes, cancel transfers, flush SQLite.
    drop(_ipc_guard);
    shutdown.finish_normal_quit(&grabber, &app_cancel);
    let should_install = updater.is_some() && store.load_settings().is_ok_and(|s| s.auto_update);
    // Release SQLite, the Tokio runtime, and the single-instance lock before
    // launching the installer so it can replace and restart the app cleanly.
    drop(shutdown);
    drop(grabber);
    drop(manager);
    drop(store);
    drop(runtime);
    drop(_instance_lock);
    if should_install && let Some(updater) = updater {
        updater.install();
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
        let endpoint = local_endpoint(dir.path());

        let (_inbox, _ipc_guard) = {
            let _guard = runtime.enter();
            manager.start(queue_cancel.clone());
            start_ipc_server(endpoint.clone(), app_cancel.clone()).unwrap()
        };
        let shutdown = ShutdownController::new(manager.clone(), Arc::clone(&runtime), queue_cancel);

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
        let shutdown = ShutdownController::new(manager.clone(), Arc::clone(&runtime), queue_cancel);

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
}
