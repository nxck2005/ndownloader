//! Main `AppShell` view wired directly to `ndownloader_core::manager::Manager`.

use crate::dialogs::{
    open_add_url_dialog, open_add_url_dialog_with_capture, open_remove_dialog,
    open_settings_dialog, open_speed_limit_dialog,
};
use crate::format::{
    RateTracker, display_name, human_bytes, human_eta, human_rate, progress_fraction,
};
use crate::grabber_view::{matches_grab_filter, render_grabber_action_bar, render_grabber_body};
use crate::inspector::render_inspector;
use crate::ipc_server::IpcInbox;
use crate::tray::{TrayAction, TrayHandle};
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, Theme, ThemeMode,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, ElementId, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, TestSupportExt as _, Window, div, px, uniform_list,
};
use ndownloader_core::grabber::{GrabItemId, GrabPackage, LinkGrabber, extract_urls};
use ndownloader_core::manager::{AddOptions, Manager};
use ndownloader_core::store::{AppSettings, Store};
use ndownloader_core::{
    Category, DownloadId, DownloadSnapshot, DownloadState, PackageId, RequestSpec,
};
use ndownloader_ipc::IpcRequest;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(700);
const STATUS_LIFE: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NavSection {
    AllDownloads,
    Active,
    Completed,
    LinkGrabber,
    Category(Category),
}

impl NavSection {
    fn id(self) -> &'static str {
        match self {
            Self::AllDownloads => "nav-all",
            Self::Active => "nav-active",
            Self::Completed => "nav-completed",
            Self::LinkGrabber => "nav-linkgrabber",
            Self::Category(Category::General) => "nav-cat-general",
            Self::Category(Category::Video) => "nav-cat-video",
            Self::Category(Category::Audio) => "nav-cat-audio",
            Self::Category(Category::Archives) => "nav-cat-archives",
            Self::Category(Category::Programs) => "nav-cat-programs",
            Self::Category(Category::Documents) => "nav-cat-documents",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::AllDownloads => "All Downloads",
            Self::Active => "Active",
            Self::Completed => "Completed",
            Self::LinkGrabber => "LinkGrabber",
            Self::Category(cat) => cat.label(),
        }
    }
}

pub struct EnqueueOutcome {
    pub added: usize,
    pub remaining: Vec<String>,
    pub error: Option<String>,
}

pub struct AppShell {
    manager: Manager,
    grabber: LinkGrabber,
    rt_handle: Option<tokio::runtime::Handle>,
    store: Store,
    settings: AppSettings,
    tray: Option<Arc<TrayHandle>>,
    ipc_inbox: Option<IpcInbox>,
    minimize_to_tray: Arc<AtomicBool>,
    force_quit: Arc<AtomicBool>,
    window_handle: AnyWindowHandle,
    section: NavSection,
    search_input: Entity<InputState>,
    search_query: String,
    rows: Vec<DownloadSnapshot>,
    visible_indices: Vec<usize>,
    grab_packages: Vec<GrabPackage>,
    grab_category_filter: Option<Category>,
    last_clipboard_text: Option<String>,
    last_clipboard_poll: Instant,
    selected_id: Option<DownloadId>,
    inspector_open: bool,
    rates: RateTracker,
    status_banner: Option<(SharedString, bool, Instant)>,
    _subscriptions: Vec<Subscription>,
}

impl AppShell {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        manager: Manager,
        grabber: LinkGrabber,
        rt_handle: Option<tokio::runtime::Handle>,
        store: Store,
        settings: AppSettings,
        tray: Option<Arc<TrayHandle>>,
        ipc_inbox: Option<IpcInbox>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let minimize_to_tray = Arc::new(AtomicBool::new(settings.minimize_to_tray));
        let force_quit = Arc::new(AtomicBool::new(false));
        let tray_active = tray.is_some();

        // Intercept window close when minimize-to-tray is active so downloads
        // keep running in the background until the user chooses Quit.
        let min_flag = Arc::clone(&minimize_to_tray);
        let quit_flag = Arc::clone(&force_quit);
        window.on_window_should_close(cx, move |window, _cx| {
            if tray_active && min_flag.load(Ordering::Relaxed) && !quit_flag.load(Ordering::Relaxed)
            {
                window.minimize_window();
                return false;
            }
            true
        });

        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter downloads..."));
        let search_sub = cx.subscribe(&search_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_query = input.read(cx).value().to_string().to_ascii_lowercase();
                this.rebuild_visible();
                cx.notify();
            }
        });

        let now = Instant::now();
        let mut shell = Self {
            manager,
            grabber,
            rt_handle,
            store,
            settings,
            tray,
            ipc_inbox,
            minimize_to_tray,
            force_quit,
            window_handle: window.window_handle(),
            section: NavSection::AllDownloads,
            search_input,
            search_query: String::new(),
            rows: Vec::new(),
            visible_indices: Vec::new(),
            grab_packages: Vec::new(),
            grab_category_filter: None,
            last_clipboard_text: None,
            last_clipboard_poll: now.checked_sub(CLIPBOARD_POLL_INTERVAL).unwrap_or(now),
            selected_id: None,
            inspector_open: false,
            rates: RateTracker::default(),
            status_banner: None,
            _subscriptions: vec![search_sub],
        };
        shell.refresh_snapshot(now);
        shell.start_poll_loop(cx);
        shell
    }

    fn start_poll_loop(&self, cx: &mut Context<Self>) {
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let pending_ipc = match this.update(cx, |shell, cx| {
                    let now = Instant::now();
                    shell.poll_tray_actions(cx);
                    shell.poll_clipboard(now, cx);
                    shell.refresh_snapshot(now);
                    cx.notify();
                    shell.drain_ipc_requests()
                }) {
                    Ok(reqs) => reqs,
                    Err(_) => break,
                };

                if !pending_ipc.is_empty()
                    && let Some(entity) = this.upgrade()
                {
                    let _ = cx.update_window(window_handle, |_, window, cx| {
                        for req in pending_ipc {
                            Self::handle_ipc_request(&entity, req, window, cx);
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn drain_ipc_requests(&self) -> Vec<IpcRequest> {
        self.ipc_inbox
            .as_ref()
            .map(IpcInbox::drain)
            .unwrap_or_default()
    }

    pub fn handle_ipc_request(
        shell: &Entity<Self>,
        req: IpcRequest,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        match req {
            IpcRequest::Ping => {}
            IpcRequest::ShowWindow => {
                cx.activate(true);
                window.activate_window();
            }
            IpcRequest::CaptureDownload(capture) => {
                cx.activate(true);
                window.activate_window();
                let default_dir = shell
                    .read(cx)
                    .settings()
                    .default_dir
                    .to_string_lossy()
                    .to_string();
                open_add_url_dialog_with_capture(
                    shell.clone(),
                    default_dir,
                    Some(capture),
                    window,
                    cx,
                );
            }
            IpcRequest::GrabLinks { urls } => {
                shell.update(cx, |s, cx| s.grab_urls(urls, false, cx));
            }
        }
    }

    fn poll_clipboard(&mut self, now: Instant, cx: &mut Context<Self>) {
        if !self.settings.clipboard_monitor {
            return;
        }
        if now.saturating_duration_since(self.last_clipboard_poll) < CLIPBOARD_POLL_INTERVAL {
            return;
        }
        self.last_clipboard_poll = now;

        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if self.last_clipboard_text.as_deref() == Some(text.as_str()) {
            return;
        }
        self.last_clipboard_text = Some(text.clone());

        let urls = extract_urls(&text);
        if !urls.is_empty() {
            // Silently add to LinkGrabber without switching tabs or stealing focus.
            self.grab_urls(urls, false, cx);
        }
    }

    fn poll_tray_actions(&mut self, cx: &mut Context<Self>) {
        let Some(tray) = &self.tray else {
            return;
        };
        for action in tray.drain_actions() {
            match action {
                TrayAction::Show => {
                    cx.activate(true);
                    let handle = self.window_handle;
                    let _ = cx.update_window(handle, |_, window, _| {
                        window.activate_window();
                    });
                }
                TrayAction::PauseAll => self.pause_all(cx),
                TrayAction::ResumeAll => self.resume_all(cx),
                TrayAction::Quit => self.quit_app(cx),
            }
        }
    }

    pub fn quit_app(&mut self, cx: &mut Context<Self>) {
        self.force_quit.store(true, Ordering::Relaxed);
        cx.quit();
    }

    pub fn refresh_snapshot(&mut self, now: Instant) {
        if let Some((_, _, at)) = &self.status_banner
            && now.saturating_duration_since(*at) >= STATUS_LIFE
        {
            self.status_banner = None;
        }
        self.rows = self.manager.snapshot();
        self.grab_packages = self.grabber.snapshot();
        self.rates.update(&self.rows, now);
        self.rebuild_visible();
    }

    fn rebuild_visible(&mut self) {
        self.visible_indices.clear();
        if self.section == NavSection::LinkGrabber {
            return;
        }
        for (idx, row) in self.rows.iter().enumerate() {
            if !matches_section(row, self.section) {
                continue;
            }
            if !self.search_query.is_empty() {
                let name = display_name(row).to_ascii_lowercase();
                let url = row.request.url.to_ascii_lowercase();
                if !name.contains(&self.search_query) && !url.contains(&self.search_query) {
                    continue;
                }
            }
            self.visible_indices.push(idx);
        }

        if let Some(sel) = self.selected_id
            && !self
                .visible_indices
                .iter()
                .any(|&idx| self.rows[idx].id == sel)
        {
            self.selected_id = self.visible_indices.first().map(|&i| self.rows[i].id);
        }
    }

    fn selected_row(&self) -> Option<&DownloadSnapshot> {
        let id = self.selected_id?;
        self.rows.iter().find(|r| r.id == id)
    }

    fn set_status(&mut self, text: impl Into<SharedString>, is_err: bool, cx: &mut Context<Self>) {
        self.status_banner = Some((text.into(), is_err, Instant::now()));
        cx.notify();
    }

    fn select_section(&mut self, section: NavSection, cx: &mut Context<Self>) {
        self.section = section;
        self.rebuild_visible();
        cx.notify();
    }

    fn select_row(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        self.selected_id = Some(id);
        cx.notify();
    }

    fn toggle_pause_selected(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        let name = display_name(&row);
        let result = match row.state {
            DownloadState::Running | DownloadState::Queued | DownloadState::Probing => self
                .manager
                .pause(row.id)
                .map(|()| format!("Paused {name}")),
            DownloadState::Paused => self
                .manager
                .resume(row.id)
                .map(|()| format!("Resumed {name}")),
            _ => return,
        };
        self.apply_action_result(result, cx);
    }

    fn cancel_selected(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        let name = display_name(&row);
        let result = self
            .manager
            .cancel(row.id)
            .map(|()| format!("Canceled {name}"));
        self.apply_action_result(result, cx);
    }

    fn retry_selected(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        let name = display_name(&row);
        let was_done = row.state == DownloadState::Done;
        let result = self.manager.retry(row.id).map(|()| {
            if was_done {
                format!("Re-downloading {name} as a new copy")
            } else {
                format!("Retrying {name}")
            }
        });
        self.apply_action_result(result, cx);
    }

    pub fn settings(&self) -> &AppSettings {
        &self.settings
    }

    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    pub fn grab_packages(&self) -> &[GrabPackage] {
        &self.grab_packages
    }

    pub fn grab_category_filter(&self) -> Option<Category> {
        self.grab_category_filter
    }

    pub fn grabber_total_count(&self) -> usize {
        self.grab_packages.iter().map(|p| p.items.len()).sum()
    }

    pub fn grabber_visible_selected_count(&self) -> usize {
        self.grab_packages
            .iter()
            .flat_map(|p| p.items.iter())
            .filter(|item| {
                item.selected
                    && !matches!(
                        item.status,
                        ndownloader_core::grabber::GrabStatus::Offline { .. }
                    )
                    && matches_grab_filter(item, &self.search_query, self.grab_category_filter)
            })
            .count()
    }

    pub fn set_grab_category_filter(&mut self, cat: Option<Category>, cx: &mut Context<Self>) {
        self.grab_category_filter = cat;
        cx.notify();
    }

    pub fn toggle_clipboard_monitor(&mut self, cx: &mut Context<Self>) {
        self.settings.clipboard_monitor = !self.settings.clipboard_monitor;
        let on = self.settings.clipboard_monitor;
        if let Err(err) = self.store.save_settings(&self.settings) {
            self.set_status(format!("Failed to save clipboard setting: {err}"), true, cx);
            return;
        }
        if on {
            self.set_status("Clipboard watch enabled for LinkGrabber", false, cx);
        } else {
            self.set_status("Clipboard watch disabled", false, cx);
        }
    }

    pub fn grab_urls(&mut self, urls: Vec<String>, switch_tab: bool, cx: &mut Context<Self>) {
        let dir = self.settings.default_dir.clone();
        let added = {
            let _guard = self.rt_handle.as_ref().map(|h| h.enter());
            self.grabber.submit_urls(urls, dir)
        };
        self.grab_packages = self.grabber.snapshot();
        if switch_tab {
            self.section = NavSection::LinkGrabber;
        }
        if added > 0 {
            self.set_status(
                format!("Grabbed {added} link(s) into LinkGrabber"),
                false,
                cx,
            );
        } else if switch_tab {
            self.set_status("All pasted links are already in LinkGrabber", false, cx);
        } else {
            cx.notify();
        }
    }

    pub fn update_grab_package(
        &mut self,
        pkg_id: PackageId,
        name: String,
        dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !name.is_empty() {
            self.grabber.rename_package(pkg_id, name);
        }
        if !dir.as_os_str().is_empty() {
            self.grabber.set_package_dir(pkg_id, dir);
        }
        self.grab_packages = self.grabber.snapshot();
        self.set_status("Updated package", false, cx);
    }

    pub fn toggle_grab_package_collapsed(&mut self, pkg_id: PackageId, cx: &mut Context<Self>) {
        self.grabber.toggle_package_collapsed(pkg_id);
        self.grab_packages = self.grabber.snapshot();
        cx.notify();
    }

    pub fn set_grab_package_selected(
        &mut self,
        pkg_id: PackageId,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        self.grabber.set_package_selected(pkg_id, selected);
        self.grab_packages = self.grabber.snapshot();
        cx.notify();
    }

    pub fn toggle_grab_item_selected(&mut self, item_id: GrabItemId, cx: &mut Context<Self>) {
        self.grabber.toggle_item_selected(item_id);
        self.grab_packages = self.grabber.snapshot();
        cx.notify();
    }

    pub fn remove_grab_item(&mut self, item_id: GrabItemId, cx: &mut Context<Self>) {
        self.grabber.remove_item(item_id);
        self.grab_packages = self.grabber.snapshot();
        cx.notify();
    }

    pub fn remove_grab_package(&mut self, pkg_id: PackageId, cx: &mut Context<Self>) {
        self.grabber.remove_package(pkg_id);
        self.grab_packages = self.grabber.snapshot();
        cx.notify();
    }

    pub fn clean_grabber(&mut self, cx: &mut Context<Self>) {
        let removed = self.grabber.remove_offline_and_duplicates();
        self.grab_packages = self.grabber.snapshot();
        if removed > 0 {
            self.set_status(
                format!("Removed {removed} offline/duplicate link(s)"),
                false,
                cx,
            );
        } else {
            self.set_status("No offline or duplicate links to clean", false, cx);
        }
    }

    pub fn clear_grabber(&mut self, cx: &mut Context<Self>) {
        self.grabber.clear();
        self.grab_packages.clear();
        self.set_status("Cleared LinkGrabber", false, cx);
    }

    pub fn start_grabbed_downloads(&mut self, start_paused: bool, cx: &mut Context<Self>) {
        let query = self.search_query.clone();
        let cat_filter = self.grab_category_filter;
        match self.grabber.start_selected_where(start_paused, |item| {
            matches_grab_filter(item, &query, cat_filter)
        }) {
            Ok(0) => self.set_status("No matching selected links to start", false, cx),
            Ok(n) => {
                self.section = NavSection::AllDownloads;
                self.refresh_snapshot(Instant::now());
                let verb = if start_paused {
                    "Added paused"
                } else {
                    "Started"
                };
                self.set_status(
                    format!("{verb} {n} download(s) from LinkGrabber"),
                    false,
                    cx,
                );
            }
            Err(err) => self.set_status(format!("Failed to start links: {err}"), true, cx),
        }
    }

    pub fn global_speed_limit_bps(&self) -> u64 {
        self.manager.global_speed_limit_bps()
    }

    pub fn save_settings(&mut self, next: AppSettings, cx: &mut Context<Self>) {
        let needs_restart = next.max_active != self.settings.max_active
            || next.threads_per_download != self.settings.threads_per_download
            || next.force_http1 != self.settings.force_http1;

        self.manager
            .set_global_speed_limit_bps(next.global_speed_limit_bps);
        self.minimize_to_tray
            .store(next.minimize_to_tray, Ordering::Relaxed);
        self.settings = next;

        if let Err(err) = self.store.save_settings(&self.settings) {
            self.set_status(format!("Failed to save settings: {err}"), true, cx);
            return;
        }
        if needs_restart {
            self.set_status(
                "Settings saved (restart app to apply concurrency/HTTP changes)",
                false,
                cx,
            );
        } else {
            self.set_status("Settings saved", false, cx);
        }
    }

    pub fn set_global_speed_limit(&mut self, bps: u64, cx: &mut Context<Self>) {
        self.manager.set_global_speed_limit_bps(bps);
        self.settings.global_speed_limit_bps = bps;
        if let Err(err) = self.store.save_settings(&self.settings) {
            self.set_status(format!("Saved cap in memory, DB error: {err}"), true, cx);
            return;
        }
        if bps == 0 {
            self.set_status("Global speed limit removed", false, cx);
        } else {
            self.set_status(
                format!("Global speed limit set to {}", human_rate(bps as f64)),
                false,
                cx,
            );
        }
    }

    pub fn enqueue_requests(
        &mut self,
        requests: Vec<RequestSpec>,
        dir: PathBuf,
        start_paused: bool,
        cx: &mut Context<Self>,
    ) -> EnqueueOutcome {
        let mut added = 0usize;
        let mut first_id: Option<DownloadId> = None;
        let mut remaining = Vec::new();
        let mut error = None;

        let mut iter = requests.into_iter();
        while let Some(req) = iter.next() {
            let url_copy = req.url.clone();
            let mut opts = AddOptions::new(req, dir.clone());
            opts.start_paused = start_paused;
            match self.manager.add(opts) {
                Ok(id) => {
                    if first_id.is_none() {
                        first_id = Some(id);
                    }
                    added += 1;
                }
                Err(err) => {
                    remaining.push(url_copy);
                    remaining.extend(iter.map(|r| r.url));
                    error = Some(err.to_string());
                    break;
                }
            }
        }

        if let Some(id) = first_id {
            self.selected_id = Some(id);
            self.section = NavSection::AllDownloads;
        }
        self.refresh_snapshot(Instant::now());

        if let Some(err) = &error {
            self.set_status(
                format!("Added {added}, {} failed: {err}", remaining.len()),
                true,
                cx,
            );
        } else if added == 1 {
            self.set_status("Added 1 download", false, cx);
        } else if added > 1 {
            self.set_status(format!("Added {added} downloads"), false, cx);
        }

        EnqueueOutcome {
            added,
            remaining,
            error,
        }
    }

    pub fn pause_all(&mut self, cx: &mut Context<Self>) {
        let mut count = 0usize;
        for row in self.rows.clone() {
            if matches!(
                row.state,
                DownloadState::Running | DownloadState::Queued | DownloadState::Probing
            ) && self.manager.pause(row.id).is_ok()
            {
                count += 1;
            }
        }
        self.refresh_snapshot(Instant::now());
        if count > 0 {
            self.set_status(format!("Paused {count} download(s)"), false, cx);
        } else {
            self.set_status("Nothing running to pause", false, cx);
        }
    }

    pub fn resume_all(&mut self, cx: &mut Context<Self>) {
        let mut count = 0usize;
        for row in self.rows.clone() {
            if row.state == DownloadState::Paused && self.manager.resume(row.id).is_ok() {
                count += 1;
            }
        }
        self.refresh_snapshot(Instant::now());
        if count > 0 {
            self.set_status(format!("Resumed {count} download(s)"), false, cx);
        } else {
            self.set_status("Nothing paused to resume", false, cx);
        }
    }

    pub fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        self.inspector_open = !self.inspector_open;
        cx.notify();
    }

    pub fn remove_download(&mut self, id: DownloadId, delete_files: bool, cx: &mut Context<Self>) {
        let name = self
            .rows
            .iter()
            .find(|r| r.id == id)
            .map(display_name)
            .unwrap_or_else(|| format!("#{}", id.0));
        let result = self
            .manager
            .remove(id, delete_files)
            .map(|()| format!("Removed {name}"));
        self.apply_action_result(result, cx);
    }

    fn apply_action_result(
        &mut self,
        result: Result<String, ndownloader_core::CoreError>,
        cx: &mut Context<Self>,
    ) {
        self.refresh_snapshot(Instant::now());
        match result {
            Ok(msg) => self.set_status(msg, false, cx),
            Err(err) => self.set_status(err.to_string(), true, cx),
        }
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if cx.theme().is_dark() {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        Theme::change(next, Some(window), cx);
        cx.notify();
    }

    fn count_section(&self, section: NavSection) -> usize {
        if section == NavSection::LinkGrabber {
            return 0;
        }
        self.rows
            .iter()
            .filter(|r| matches_section(r, section))
            .count()
    }

    fn render_nav_item(
        &self,
        section: NavSection,
        badge: Option<usize>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = self.section == section;
        let theme = cx.theme();
        let hover_bg = theme.sidebar_accent;
        let badge_bg = theme.muted;
        let badge_fg = theme.muted_foreground;
        let bg = if selected { hover_bg } else { theme.sidebar };
        let fg = if selected {
            theme.sidebar_accent_foreground
        } else {
            theme.sidebar_foreground
        };

        h_flex()
            .id(ElementId::Name(section.id().into()))
            .test_support()
            .w_full()
            .px_2p5()
            .py_1p5()
            .rounded_md()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .bg(bg)
            .text_color(fg)
            .text_sm()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_section(section, cx);
            }))
            .child(section.title())
            .when_some(badge, move |this, count| {
                this.child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .text_xs()
                        .bg(badge_bg)
                        .text_color(badge_fg)
                        .child(count.to_string()),
                )
            })
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sidebar_bg = theme.sidebar;
        let sidebar_border = theme.sidebar_border;
        let muted_fg = theme.muted_foreground;

        v_flex()
            .w(px(216.))
            .h_full()
            .flex_shrink_0()
            .bg(sidebar_bg)
            .border_r_1()
            .border_color(sidebar_border)
            .p_3()
            .gap_4()
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().font_semibold().child("ndownloader"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(env!("CARGO_PKG_VERSION")),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(self.render_nav_item(
                        NavSection::AllDownloads,
                        Some(self.rows.len()),
                        cx,
                    ))
                    .child(self.render_nav_item(
                        NavSection::Active,
                        Some(self.count_section(NavSection::Active)),
                        cx,
                    ))
                    .child(self.render_nav_item(
                        NavSection::Completed,
                        Some(self.count_section(NavSection::Completed)),
                        cx,
                    ))
                    .child(self.render_nav_item(
                        NavSection::LinkGrabber,
                        Some(self.grabber_total_count()),
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("CATEGORIES"),
                    )
                    .children(Category::ALL.into_iter().map(|cat| {
                        let count = self.count_section(NavSection::Category(cat));
                        self.render_nav_item(
                            NavSection::Category(cat),
                            (count > 0).then_some(count),
                            cx,
                        )
                    })),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_dark = theme.is_dark();

        h_flex()
            .h(px(46.))
            .w_full()
            .px_4()
            .gap_3()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .child(self.section.title()),
                    )
                    .child(
                        div()
                            .w(px(190.))
                            .child(Input::new(&self.search_input).small().cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("add-url")
                            .primary()
                            .small()
                            .label("Add URL")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let default_dir =
                                    this.settings.default_dir.to_string_lossy().to_string();
                                let shell = cx.entity();
                                open_add_url_dialog(shell, default_dir, window, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-btn")
                            .ghost()
                            .small()
                            .label("Settings")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let current = this.settings.clone();
                                let shell = cx.entity();
                                open_settings_dialog(shell, current, window, cx);
                            })),
                    )
                    .child(
                        Button::new("toggle-theme")
                            .ghost()
                            .small()
                            .label(if is_dark { "Light" } else { "Dark" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx);
                            })),
                    )
                    .child(
                        Button::new("quit-btn")
                            .ghost()
                            .small()
                            .label("Quit")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.quit_app(cx);
                            })),
                    ),
            )
    }

    fn render_action_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let selected = self.selected_row();

        let (pause_label, can_toggle_pause) = match selected.map(|r| &r.state) {
            Some(DownloadState::Paused) => ("Resume", true),
            Some(DownloadState::Running | DownloadState::Queued | DownloadState::Probing) => {
                ("Pause", true)
            }
            _ => ("Pause", false),
        };
        let can_cancel = selected.is_some_and(|r| !r.state.is_terminal());
        let can_retry = selected.is_some_and(|r| r.state.is_terminal());
        let has_selection = selected.is_some();

        h_flex()
            .h(px(36.))
            .w_full()
            .px_4()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new("action-pause-resume")
                            .ghost()
                            .xsmall()
                            .label(pause_label)
                            .disabled(!can_toggle_pause)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_pause_selected(cx);
                            })),
                    )
                    .child(
                        Button::new("action-cancel")
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .disabled(!can_cancel)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_selected(cx);
                            })),
                    )
                    .child(
                        Button::new("action-retry")
                            .ghost()
                            .xsmall()
                            .label("Retry")
                            .disabled(!can_retry)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.retry_selected(cx);
                            })),
                    )
                    .child(
                        Button::new("action-remove")
                            .ghost()
                            .xsmall()
                            .label("Remove")
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(row) = this.selected_row().cloned() {
                                    let shell = cx.entity();
                                    open_remove_dialog(shell, row, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("action-inspector")
                            .ghost()
                            .xsmall()
                            .label(if self.inspector_open {
                                "Hide Details"
                            } else {
                                "Details"
                            })
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_inspector(cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new("action-pause-all")
                            .ghost()
                            .xsmall()
                            .label("Pause All")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pause_all(cx);
                            })),
                    )
                    .child(
                        Button::new("action-resume-all")
                            .ghost()
                            .xsmall()
                            .label("Resume All")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.resume_all(cx);
                            })),
                    ),
            )
    }

    fn render_table_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .h(px(30.))
            .w_full()
            .px_4()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.muted)
            .text_xs()
            .font_medium()
            .text_color(theme.muted_foreground)
            .child(div().flex_1().min_w(px(160.)).child("Name"))
            .child(div().w(px(230.)).child("Progress / Status"))
            .child(div().w(px(120.)).child("Size"))
            .child(div().w(px(90.)).child("Speed"))
            .child(div().w(px(68.)).child("ETA"))
            .child(div().w(px(76.)).child("Category"))
    }

    fn render_download_row(
        &self,
        row: &DownloadSnapshot,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let id = row.id;
        let name = display_name(row);
        let speed = if row.state == DownloadState::Running {
            self.rates.speed_of(id)
        } else {
            0.0
        };

        let bg = if selected {
            theme.accent
        } else {
            theme.background
        };
        let hover_bg = theme.muted;
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let primary = theme.primary;
        let danger = theme.danger;
        let bar_bg = theme.muted;

        let marker = if selected { "▸ " } else { "  " };
        let frac = match &row.state {
            DownloadState::Done => Some(1.0),
            _ => progress_fraction(row.progress.done, row.progress.total),
        };

        let size_text = match (&row.state, row.progress.total) {
            (DownloadState::Done, Some(total)) if total > 0 => human_bytes(total),
            (_, Some(total)) if total > 0 => {
                format!(
                    "{} / {}",
                    human_bytes(row.progress.done),
                    human_bytes(total)
                )
            }
            _ if row.progress.done > 0 => human_bytes(row.progress.done),
            _ => "—".to_string(),
        };

        let speed_text = if speed > 0.0 {
            human_rate(speed)
        } else {
            "—".to_string()
        };

        let eta_text = match (&row.state, row.progress.total) {
            (DownloadState::Running, Some(total)) if total > row.progress.done => {
                human_eta(total - row.progress.done, speed).unwrap_or_else(|| "—".to_string())
            }
            _ => "—".to_string(),
        };

        let status_line = match &row.state {
            DownloadState::Running => match frac {
                Some(f) => format!("Downloading · {:5.1}%", f * 100.0),
                None => "Downloading (single stream)".to_string(),
            },
            DownloadState::Failed { message } => format!("Failed: {message}"),
            other => other.label().to_string(),
        };
        let is_failed = matches!(row.state, DownloadState::Failed { .. });
        let status_color = if is_failed { danger } else { muted_fg };

        h_flex()
            .id(ElementId::Name(format!("download-row-{}", id.0).into()))
            .test_support()
            .h(px(44.))
            .w_full()
            .px_4()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .text_sm()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_row(id, cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w(px(160.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(format!("{marker}{name}")),
            )
            .child(
                v_flex()
                    .w(px(230.))
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(status_color)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(status_line),
                    )
                    .when_some(frac, move |el, f| {
                        let fill_w = (f * 230.0).round() as f32;
                        el.child(
                            div()
                                .h(px(4.))
                                .w(px(230.))
                                .rounded_sm()
                                .bg(bar_bg)
                                .overflow_hidden()
                                .child(div().h_full().w(px(fill_w)).bg(primary)),
                        )
                    }),
            )
            .child(
                div()
                    .w(px(120.))
                    .text_xs()
                    .text_color(muted_fg)
                    .child(size_text),
            )
            .child(
                div()
                    .w(px(90.))
                    .text_xs()
                    .text_color(muted_fg)
                    .child(speed_text),
            )
            .child(
                div()
                    .w(px(68.))
                    .text_xs()
                    .text_color(muted_fg)
                    .child(eta_text),
            )
            .child(
                div()
                    .w(px(76.))
                    .text_xs()
                    .text_color(muted_fg)
                    .child(row.category.label()),
            )
    }

    fn render_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted_fg = cx.theme().muted_foreground;
        if self.section == NavSection::LinkGrabber {
            return render_grabber_body(self, cx).into_any_element();
        }

        if self.visible_indices.is_empty() {
            let subtitle = if !self.search_query.is_empty() {
                "No downloads match your search filter."
            } else {
                "Click Add URL to start a download."
            };
            return v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.render_table_header(cx))
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .p_6()
                        .gap_2()
                        .child(
                            div()
                                .text_base()
                                .font_medium()
                                .child(format!("{} is empty", self.section.title())),
                        )
                        .child(div().text_sm().text_color(muted_fg).child(subtitle)),
                )
                .into_any_element();
        }

        let count = self.visible_indices.len();
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(self.render_table_header(cx))
            .child(
                uniform_list(
                    "downloads-list",
                    count,
                    cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                        range
                            .filter_map(|vis_i| {
                                let row_idx = *this.visible_indices.get(vis_i)?;
                                let row = this.rows.get(row_idx)?;
                                let selected = this.selected_id == Some(row.id);
                                Some(this.render_download_row(row, selected, cx))
                            })
                            .collect()
                    }),
                )
                .flex_1()
                .min_h_0()
                .w_full(),
            )
            .into_any_element()
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let active = self.count_section(NavSection::Active);
        let completed = self.count_section(NavSection::Completed);
        let total_speed: f64 = self
            .rows
            .iter()
            .filter(|r| r.state == DownloadState::Running)
            .map(|r| self.rates.speed_of(r.id))
            .sum();

        let (left_text, left_color) = match &self.status_banner {
            Some((msg, true, _)) => (format!("! {msg}"), theme.danger),
            Some((msg, false, _)) => (msg.to_string(), theme.foreground),
            None => (
                format!(
                    "{active} active · {} · {completed} completed",
                    human_rate(total_speed)
                ),
                theme.muted_foreground,
            ),
        };

        let cap = self.manager.global_speed_limit_bps();
        let cap_label = if cap > 0 {
            format!("Cap: {}", human_rate(cap as f64))
        } else {
            "Speed: Unlimited".to_string()
        };
        let proto = if self.settings.force_http1 {
            "HTTP/1.1"
        } else {
            "HTTP/2"
        };

        h_flex()
            .h(px(30.))
            .w_full()
            .px_4()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .child(div().text_color(left_color).child(left_text))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("speed-cap-btn")
                            .ghost()
                            .xsmall()
                            .label(cap_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let current = this.manager.global_speed_limit_bps();
                                let shell = cx.entity();
                                open_speed_limit_dialog(shell, current, window, cx);
                            })),
                    )
                    .child(div().text_color(theme.muted_foreground).child(proto)),
            )
    }
}

impl Render for AppShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().background;
        let fg = cx.theme().foreground;

        let selected_for_inspector =
            if self.inspector_open && self.section != NavSection::LinkGrabber {
                self.selected_row().cloned()
            } else {
                None
            };

        let action_bar = if self.section == NavSection::LinkGrabber {
            render_grabber_action_bar(self, cx).into_any_element()
        } else {
            self.render_action_bar(cx).into_any_element()
        };

        h_flex()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .child(self.render_toolbar(cx))
                    .child(action_bar)
                    .child(self.render_body(cx))
                    .when_some(selected_for_inspector, |this, row| {
                        let ws = self.rates.worker_speeds_of(row.id).to_vec();
                        this.child(render_inspector(&row, &ws, cx))
                    })
                    .child(self.render_status_bar(cx)),
            )
    }
}

fn matches_section(row: &DownloadSnapshot, section: NavSection) -> bool {
    match section {
        NavSection::AllDownloads => true,
        NavSection::Active => !row.state.is_terminal(),
        NavSection::Completed => row.state == DownloadState::Done,
        NavSection::LinkGrabber => false,
        NavSection::Category(cat) => row.category == cat,
    }
}

#[cfg(test)]
mod tests {
    use super::{AppShell, NavSection};
    use gpui_kit::base::Root;
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, ClipboardItem, Entity, TestAppContext, px, size};
    use ndownloader_core::grabber::LinkGrabber;
    use ndownloader_core::manager::{AddOptions, Manager, ManagerOptions};
    use ndownloader_core::store::{AppSettings, Store};
    use ndownloader_core::{Category, DownloadState, RequestSpec};
    use std::path::PathBuf;
    use std::time::Instant;

    fn test_manager() -> (Manager, LinkGrabber, Store) {
        let store = Store::open_in_memory().unwrap();
        let manager = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();
        let grabber = LinkGrabber::new(manager.clone());
        (manager, grabber, store)
    }

    #[gpui_kit::test]
    fn sidebar_navigation_and_theme_toggle_work(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1100.), px(680.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager,
                    grabber,
                    None,
                    store,
                    AppSettings::default(),
                    None,
                    None,
                    window,
                    cx,
                )
            });
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let shell = shell.expect("AppShell mounted");

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).section, NavSection::AllDownloads);

            window.click("nav-linkgrabber", cx);
            assert_eq!(shell.read(cx).section, NavSection::LinkGrabber);

            let before_dark = cx.theme().is_dark();
            window.click("toggle-theme", cx);
            assert_ne!(cx.theme().is_dark(), before_dark);
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn row_selection_filtering_and_queue_controls_mutate_manager(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();

        let mut video = AddOptions::new(
            RequestSpec::new("https://example.com/movie.mkv"),
            PathBuf::from("/tmp"),
        );
        video.category = Some(Category::Video);
        video.start_paused = true;
        let id_video = manager.add(video).unwrap();

        let mut archive = AddOptions::new(
            RequestSpec::new("https://example.com/distro.iso"),
            PathBuf::from("/tmp"),
        );
        archive.category = Some(Category::Archives);
        archive.start_paused = true;
        let id_archive = manager.add(archive).unwrap();

        let mgr_check = manager.clone();
        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1100.), px(680.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager,
                    grabber,
                    None,
                    store,
                    AppSettings::default(),
                    None,
                    None,
                    window,
                    cx,
                )
            });
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let shell = shell.expect("AppShell mounted");

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).visible_indices.len(), 2);

            // Filter to Video category -> only the movie row remains visible.
            window.click("nav-cat-video", cx);
            assert_eq!(shell.read(cx).visible_indices.len(), 1);

            // Select the video row and resume it (Paused -> Queued).
            window.click(
                gpui_kit::ElementId::Name(format!("download-row-{}", id_video.0).into()),
                cx,
            );
            assert_eq!(shell.read(cx).selected_id, Some(id_video));
            window.click("action-pause-resume", cx);
            let snap = mgr_check
                .snapshot()
                .into_iter()
                .find(|r| r.id == id_video)
                .unwrap();
            assert_eq!(snap.state, DownloadState::Queued);

            // Cancel it -> state becomes Canceled; then remove it.
            window.click("action-cancel", cx);
            let snap = mgr_check
                .snapshot()
                .into_iter()
                .find(|r| r.id == id_video)
                .unwrap();
            assert_eq!(snap.state, DownloadState::Canceled);

            window.click("action-remove", cx);
            window.click("remove-confirm", cx);
            assert!(mgr_check.snapshot().iter().all(|r| r.id != id_video));
            assert!(mgr_check.snapshot().iter().any(|r| r.id == id_archive));
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn add_url_speed_cap_and_inspector_workflows(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let mgr_check = manager.clone();
        let store_check = store.clone();

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1160.), px(720.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager,
                    grabber,
                    None,
                    store,
                    AppSettings::default(),
                    None,
                    None,
                    window,
                    cx,
                )
            });
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let shell = shell.expect("AppShell mounted");

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);

            // Open Add URL modal (auto-focused on URL input), type a URL, mark start paused, and submit.
            window.click("add-url", cx);
            window.input("https://example.com/release.tar.zst", cx);
            window.click("add-start-paused", cx);
            window.click("add-confirm", cx);

            let snaps = mgr_check.snapshot();
            assert_eq!(snaps.len(), 1);
            assert_eq!(snaps[0].request.url, "https://example.com/release.tar.zst");
            assert_eq!(snaps[0].state, DownloadState::Paused);
            assert_eq!(shell.read(cx).selected_id, Some(snaps[0].id));

            // Open and close the bottom inspector on the selected row.
            window.click("action-inspector", cx);
            assert!(shell.read(cx).inspector_open);
            window.click("close-inspector", cx);
            assert!(!shell.read(cx).inspector_open);

            // Open Speed Cap dialog and pick 1 MiB/s preset.
            window.click("speed-cap-btn", cx);
            window.click("speed-1m", cx);
            window.click("speed-apply", cx);
            assert_eq!(mgr_check.global_speed_limit_bps(), 1024 * 1024);
            assert_eq!(
                store_check.load_settings().unwrap().global_speed_limit_bps,
                1024 * 1024
            );

            // Open Settings dialog, toggle HTTP/1.1 & tray checkboxes, and save.
            window.click("settings-btn", cx);
            window.click("settings-force-http1", cx);
            window.click("settings-minimize-tray", cx);
            window.click("settings-save", cx);

            let persisted = store_check.load_settings().unwrap();
            assert!(!persisted.force_http1);
            assert!(!persisted.minimize_to_tray);
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn linkgrabber_clipboard_package_edit_and_move_to_downloads(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let mgr_check = manager.clone();

        let settings = AppSettings {
            clipboard_monitor: true,
            ..AppSettings::default()
        };

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1160.), px(720.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager, grabber, None, store, settings, None, None, window, cx,
                )
            });
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let shell = shell.expect("AppShell mounted");

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);

            // Clipboard monitor collects URLs silently without switching away from AllDownloads.
            cx.write_to_clipboard(ClipboardItem::new_string(
                "Grab https://cdn.example/pack/a.zip and https://cdn.example/pack/b.mkv".into(),
            ));
            shell.update(cx, |s, cx| s.poll_clipboard(Instant::now(), cx));
            assert_eq!(shell.read(cx).section, NavSection::AllDownloads);
            assert_eq!(shell.read(cx).grabber_total_count(), 2);

            // Navigate to LinkGrabber, rename package via modal, then start paused.
            window.click("nav-linkgrabber", cx);
            assert_eq!(shell.read(cx).section, NavSection::LinkGrabber);
            window.render_frame(cx);

            let pkg_id = shell.read(cx).grab_packages()[0].id;
            window.click(
                gpui_kit::ElementId::Name(format!("grab-edit-pkg-{}", pkg_id.0).into()),
                cx,
            );
            window.click("edit-pkg-save", cx);

            window.click("grab-start-paused", cx);
            assert_eq!(shell.read(cx).section, NavSection::AllDownloads);
            assert_eq!(shell.read(cx).grabber_total_count(), 0);
            assert_eq!(mgr_check.snapshot().len(), 2);
            assert!(
                mgr_check
                    .snapshot()
                    .iter()
                    .all(|r| r.state == DownloadState::Paused)
            );
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn browser_capture_opens_prefilled_dialog_and_grab_links_is_silent(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let mgr_check = manager.clone();

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1160.), px(720.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager,
                    grabber,
                    None,
                    store,
                    AppSettings::default(),
                    None,
                    None,
                    window,
                    cx,
                )
            });
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let shell = shell.expect("AppShell mounted");

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);

            // GrabLinks updates LinkGrabber silently without leaving AllDownloads.
            AppShell::handle_ipc_request(
                &shell,
                ndownloader_ipc::IpcRequest::GrabLinks {
                    urls: vec!["https://files.example/pack/item1.zip".into()],
                },
                window,
                cx,
            );
            assert_eq!(shell.read(cx).section, NavSection::AllDownloads);
            assert_eq!(shell.read(cx).grabber_total_count(), 1);

            // CaptureDownload pops the pre-filled Add URL modal carrying cookies, Referer, and UA.
            AppShell::handle_ipc_request(
                &shell,
                ndownloader_ipc::IpcRequest::CaptureDownload(ndownloader_ipc::BrowserCapture {
                    url: "https://cdn.example/private/release.iso".into(),
                    suggested_filename: Some("release.iso".into()),
                    referer: Some("https://cdn.example/downloads".into()),
                    user_agent: Some("Firefox/135.0".into()),
                    cookies: Some("session=tok123".into()),
                    mime_type: Some("application/octet-stream".into()),
                    browser: Some("firefox".into()),
                }),
                window,
                cx,
            );
            window.click("add-start-paused", cx);
            window.click("add-confirm", cx);

            let snaps = mgr_check.snapshot();
            assert_eq!(snaps.len(), 1);
            let req = &snaps[0].request;
            assert_eq!(req.url, "https://cdn.example/private/release.iso");
            assert_eq!(req.suggested_filename.as_deref(), Some("release.iso"));
            assert_eq!(
                req.referer.as_deref(),
                Some("https://cdn.example/downloads")
            );
            assert_eq!(req.user_agent.as_deref(), Some("Firefox/135.0"));
            assert_eq!(req.cookies.as_deref(), Some("session=tok123"));
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn add_url_dialog_keeps_unadded_urls_on_partial_db_failure_without_duplicates(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("add-partial-fail.sqlite");
        let store = Store::open(&db_path).unwrap();
        let manager = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();
        let grabber = LinkGrabber::new(manager.clone());
        let mgr_check = manager.clone();

        let settings = AppSettings {
            default_dir: dir.path().to_path_buf(),
            ..AppSettings::default()
        };

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1160.), px(720.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager, grabber, None, store, settings, None, None, window, cx,
                )
            });
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let _shell = shell.expect("AppShell mounted");

        // Inject a SQLite trigger that rejects the 2nd insert into `downloads`.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_second_add
             BEFORE INSERT ON downloads
             WHEN (SELECT COUNT(*) FROM downloads) >= 1
             BEGIN
                 SELECT RAISE(ABORT, 'injected add failure');
             END;",
        )
        .unwrap();

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("add-url", cx);
            window.input(
                "https://a.example/one.zip https://a.example/two.zip https://a.example/three.zip",
                cx,
            );
            window.click("add-start-paused", cx);
            window.click("add-confirm", cx);

            // First link was added; dialog stayed open with only the two remaining links.
            let first_pass = mgr_check.snapshot();
            assert_eq!(first_pass.len(), 1);
            assert_eq!(first_pass[0].request.url, "https://a.example/one.zip");

            // Drop trigger and click Download again -> adds remaining 2 with no duplicates.
            conn.execute_batch("DROP TRIGGER fail_second_add;").unwrap();
            window.click("add-confirm", cx);

            let urls: Vec<String> = mgr_check
                .snapshot()
                .into_iter()
                .map(|r| r.request.url)
                .collect();
            assert_eq!(
                urls,
                vec![
                    "https://a.example/one.zip",
                    "https://a.example/two.zip",
                    "https://a.example/three.zip",
                ]
            );
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn linkgrabber_filter_starts_only_matching_selected_items_and_keeps_hidden_selected(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let mgr_check = manager.clone();

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1160.), px(720.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager,
                    grabber,
                    None,
                    store,
                    AppSettings::default(),
                    None,
                    None,
                    window,
                    cx,
                )
            });
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let shell = shell.expect("AppShell mounted");

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            shell.update(cx, |s, cx| {
                s.grab_urls(
                    vec![
                        "https://cdn.example/pack/movie.mkv".into(),
                        "https://cdn.example/pack/archive.zip".into(),
                    ],
                    true,
                    cx,
                );
            });
            window.render_frame(cx);

            // Collapse the package to verify collapsed packages still count as visible.
            let pkg_id = shell.read(cx).grab_packages()[0].id;
            shell.update(cx, |s, cx| s.toggle_grab_package_collapsed(pkg_id, cx));

            // Filter to Video: only movie.mkv matches; archive.zip is hidden.
            window.click("grab-filter-video", cx);
            assert_eq!(shell.read(cx).grabber_visible_selected_count(), 1);

            // Click Add Paused -> starts ONLY movie.mkv, leaves archive.zip in LinkGrabber & selected.
            window.click("grab-start-paused", cx);
            let snaps = mgr_check.snapshot();
            assert_eq!(snaps.len(), 1);
            assert_eq!(snaps[0].request.url, "https://cdn.example/pack/movie.mkv");

            let remaining = shell.read(cx).grab_packages();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].items.len(), 1);
            assert_eq!(
                remaining[0].items[0].request.url,
                "https://cdn.example/pack/archive.zip"
            );
            assert!(
                remaining[0].items[0].selected,
                "hidden item should remain selected in LinkGrabber"
            );
        })
        .expect("window update succeeded");
    }
}
