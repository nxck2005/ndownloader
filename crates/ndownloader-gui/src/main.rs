//! GPUI desktop application entrypoint for `ndownloader`.

extern crate gpui_kit as gpui;

mod app;
mod dialogs;
mod format;
mod inspector;

use app::AppShell;
use gpui_kit::component::Theme;
use gpui_kit::{
    App, AppContext as _, Bounds, Pixels, TaskExt as _, WindowBounds, WindowOptions, px, size,
};
use ndownloader_core::client::{ClientOptions, build_client};
use ndownloader_core::manager::{Manager, ManagerOptions};
use ndownloader_core::store::{Store, default_data_dir};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn default_window_bounds(cx: &App) -> Bounds<Pixels> {
    Bounds::centered(None, size(px(1160.), px(720.)), cx)
}

fn main() {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to start Tokio runtime"),
    );

    let db_path = default_data_dir().join("ndownloader.sqlite");
    let store = Store::open(&db_path).expect("failed to open SQLite store");
    let settings = store.load_settings().unwrap_or_default();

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
    let queue_cancel = CancellationToken::new();
    {
        let _guard = runtime.enter();
        manager.start(queue_cancel.clone());
    }

    let manager_gui = manager.clone();
    let store_gui = store.clone();
    let settings_gui = settings.clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::sync_system_appearance(None, cx);

            let bounds = default_window_bounds(cx);
            let manager_win = manager_gui.clone();
            let store_win = store_gui.clone();
            let settings_win = settings_gui.clone();
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| AppShell::new(manager_win, store_win, settings_win, window, cx))
                },
            )
            .detach_and_log_err(cx);
        });

    // Clean shutdown: cancel active transfers and wait for `.ndpart` / SQLite flush.
    queue_cancel.cancel();
    let _ = runtime.block_on(manager.wait());
}
