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
use ndownloader_ipc::IpcRequest;
use ndownloader_ipc::transport::{IPC_PATH_ENV, local_endpoint, send_local_request};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;
use tray::{
    SingleInstanceLock, TrayHandle, WINDOWS_OS_SHUTDOWN_BUDGET, install_windows_shutdown_hook,
};
use updater::Updater;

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
    let queue_cancel = CancellationToken::new();
    let (ipc_inbox, _ipc_guard) = {
        let _guard = runtime.enter();
        manager.start(queue_cancel.clone());
        match start_ipc_server(ipc_endpoint, queue_cancel.clone()) {
            Ok((inbox, guard)) => (Some(inbox), Some(guard)),
            Err(err) => {
                eprintln!("ndownloader: failed to start local IPC server: {err}");
                (None, None)
            }
        }
    };

    let updater = Updater::for_installed_app(&data_dir, queue_cancel.clone());
    let shutdown_done = Arc::new(AtomicBool::new(false));
    let shutdown_for_os: Arc<dyn Fn() + Send + Sync> = {
        let done = Arc::clone(&shutdown_done);
        let grabber = grabber.clone();
        let queue_cancel = queue_cancel.clone();
        let manager = manager.clone();
        let runtime = Arc::clone(&runtime);
        Arc::new(move || {
            if done.swap(true, Ordering::AcqRel) {
                return;
            }
            grabber.cancel_probes();
            queue_cancel.cancel();
            let _ = runtime.block_on(tokio::time::timeout(
                WINDOWS_OS_SHUTDOWN_BUDGET,
                manager.wait(),
            ));
        })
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
                    install_windows_shutdown_hook(window, os_shutdown_win);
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
    if !shutdown_done.swap(true, Ordering::AcqRel) {
        grabber.cancel_probes();
        queue_cancel.cancel();
        let _ = runtime.block_on(manager.wait());
    }
    let should_install = updater.is_some() && store.load_settings().is_ok_and(|s| s.auto_update);
    // Release SQLite, the Tokio runtime, and the single-instance lock before
    // launching the installer so it can replace and restart the app cleanly.
    drop(grabber);
    drop(manager);
    drop(store);
    drop(runtime);
    drop(_instance_lock);
    if should_install && let Some(updater) = updater {
        updater.install();
    }
}
