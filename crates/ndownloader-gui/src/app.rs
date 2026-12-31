//! Main `AppShell` view wired directly to `ndownloader_core::manager::Manager`.

use crate::browsers::{self, Browser};
use crate::dialogs::{
    open_add_dialog, open_browser_dialog, open_capture_dialog, open_paste_grab_dialog,
    open_speed_limit_dialog,
};
use crate::downloads_view::render_downloads;
use crate::format::{RateTracker, count_of, display_name, human_rate, name_from_url};
use crate::grabber_view::{matches_grab_filter, render_grabber};
use crate::inspector::render_details;
use crate::ipc_server::IpcInbox;
use crate::settings_view::render_settings;
use crate::tray::{TrayAction, TrayHandle, hide_to_tray, show_from_tray};
use crate::ui::{Palette, apply_theme, arrow_mark, category_icon, icon, keycap};
use crate::updater::Updater;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, AnyWindowHandle, App, AppContext as _, ClickEvent, Context, Decorations, Entity,
    FontFeatures, InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    Window, actions, div, px,
};
use ndownloader_core::grabber::{
    DuplicateStatus, GrabItem, GrabItemId, GrabPackage, GrabStatus, LinkGrabber, extract_urls,
};
use ndownloader_core::manager::{AddOptions, Manager};
use ndownloader_core::store::{AppSettings, Store};
use ndownloader_core::{
    Category, CoreError, DownloadId, DownloadSnapshot, DownloadState, PackageId, RequestSpec,
};
use ndownloader_ipc::{BrowserCapture, IpcRequest};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

actions!(ndownloader, [AddDownload, FindInList, PasteLinks]);

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(700);
const STATUS_LIFE: Duration = Duration::from_secs(4);
const SIDEBAR_WIDTH: f32 = 232.;
const DETAILS_WIDTH: f32 = 336.;
pub const BAR_HEIGHT: f32 = 56.;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NavSection {
    AllDownloads,
    Active,
    Completed,
    LinkGrabber,
    Category(Category),
    Settings,
}

impl NavSection {
    fn id(self) -> &'static str {
        match self {
            Self::AllDownloads => "nav-all",
            Self::Active => "nav-active",
            Self::Completed => "nav-completed",
            Self::LinkGrabber => "nav-linkgrabber",
            Self::Settings => "nav-settings",
            Self::Category(Category::General) => "nav-cat-general",
            Self::Category(Category::Video) => "nav-cat-video",
            Self::Category(Category::Audio) => "nav-cat-audio",
            Self::Category(Category::Archives) => "nav-cat-archives",
            Self::Category(Category::Programs) => "nav-cat-programs",
            Self::Category(Category::Documents) => "nav-cat-documents",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::AllDownloads => "All downloads",
            Self::Active => "Active",
            Self::Completed => "Finished",
            Self::LinkGrabber => "LinkGrabber",
            Self::Settings => "Settings",
            Self::Category(cat) => cat.label(),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::AllDownloads => IconName::Download,
            Self::Active => IconName::Clock,
            Self::Completed => IconName::CircleCheck,
            Self::LinkGrabber => IconName::Link,
            Self::Settings => IconName::Settings,
            Self::Category(cat) => category_icon(cat),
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
    /// Settings the engine was started with; some changes only apply on restart.
    started_with: AppSettings,
    tray: Option<Arc<TrayHandle>>,
    ipc_inbox: Option<IpcInbox>,
    pub updater: Option<Updater>,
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
    sticky_warning: Option<SharedString>,
    status_banner: Option<(SharedString, bool, Instant)>,
    firefox_pings: u64,
    chromium_pings: u64,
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
                hide_to_tray(window);
                return false;
            }
            true
        });

        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let search_sub = cx.subscribe(&search_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_query = input.read(cx).value().to_string().to_ascii_lowercase();
                this.rebuild_visible();
                cx.notify();
            }
        });

        Self::bind_shortcuts(window, cx);

        let now = Instant::now();
        let mut shell = Self {
            manager,
            grabber,
            rt_handle,
            store,
            started_with: settings.clone(),
            settings,
            tray,
            ipc_inbox,
            updater: None,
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
            sticky_warning: None,
            status_banner: None,
            firefox_pings: 0,
            chromium_pings: 0,
            _subscriptions: vec![search_sub],
        };
        shell.refresh_snapshot(now);
        shell.start_poll_loop(cx);
        shell
    }

    fn bind_shortcuts(window: &Window, cx: &mut Context<Self>) {
        cx.bind_keys(if cfg!(target_os = "macos") {
            [
                KeyBinding::new("cmd-n", AddDownload, None),
                KeyBinding::new("cmd-f", FindInList, None),
                KeyBinding::new("cmd-v", PasteLinks, None),
            ]
        } else {
            [
                KeyBinding::new("ctrl-n", AddDownload, None),
                KeyBinding::new("ctrl-f", FindInList, None),
                KeyBinding::new("ctrl-v", PasteLinks, None),
            ]
        });
        Self::on_shortcut::<AddDownload>(window, cx, |shell, window, cx| {
            open_add_dialog(shell, String::new(), window, cx);
        });
        Self::on_shortcut::<FindInList>(window, cx, |shell, window, cx| {
            let s = shell.read(cx);
            if s.section == NavSection::Settings {
                return;
            }
            let input = s.search_input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        Self::on_shortcut::<PasteLinks>(window, cx, Self::paste_links);
    }

    /// Handles `A` for the whole app, so it works whatever has focus. A focused
    /// text field still gets first say, which keeps Ctrl V pasting text there.
    fn on_shortcut<A: Action>(
        window: &Window,
        cx: &mut Context<Self>,
        run: fn(Entity<Self>, &mut Window, &mut App),
    ) {
        let handle = window.window_handle();
        let shell = cx.weak_entity();
        let app: &mut App = cx;
        app.on_action(move |_: &A, cx| {
            let shell = shell.clone();
            // The window is busy dispatching this key press until we return.
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    if let Some(shell) = shell.upgrade()
                        && !window.has_active_dialog(cx)
                    {
                        run(shell, window, cx);
                    }
                });
            });
        });
    }

    /// Takes links from the clipboard to where the user is: LinkGrabber
    /// collects them, every other page opens the Add dialog with them.
    pub fn paste_links(shell: Entity<Self>, window: &mut Window, cx: &mut App) {
        let text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        let urls = extract_urls(&text);
        if shell.read(cx).section != NavSection::LinkGrabber {
            open_add_dialog(shell, urls.join("\n"), window, cx);
        } else if urls.is_empty() {
            open_paste_grab_dialog(shell, window, cx);
        } else {
            shell.update(cx, |s, cx| s.grab_urls(urls, true, cx));
        }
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
                    shell.poll_updates(now);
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
        cx: &mut App,
    ) {
        if let IpcRequest::Ping {
            browser: Some(name),
        }
        | IpcRequest::CaptureDownload(BrowserCapture {
            browser: Some(name),
            ..
        }) = &req
        {
            shell.update(cx, |s, cx| s.heard_from_browser(name, cx));
        }
        match req {
            IpcRequest::Ping { .. } => {}
            IpcRequest::ShowWindow => {
                cx.activate(true);
                show_from_tray(window);
            }
            IpcRequest::CaptureDownload(capture) => {
                cx.activate(true);
                show_from_tray(window);
                open_capture_dialog(shell.clone(), capture, window, cx);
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
                        show_from_tray(window);
                    });
                }
                TrayAction::PauseAll => self.pause_all(cx),
                TrayAction::ResumeAll => self.resume_all(cx),
                TrayAction::Quit => self.quit_app(cx),
            }
        }
    }

    fn poll_updates(&mut self, now: Instant) {
        if self.settings.auto_update
            && let (Some(updater), Some(runtime)) = (&mut self.updater, &self.rt_handle)
        {
            updater.poll(now, &self.manager, runtime);
        }
    }

    /// The version that is downloaded and waiting to be installed.
    fn update_ready(&self) -> Option<String> {
        let updater = self.updater.as_ref().filter(|_| self.settings.auto_update);
        updater.and_then(Updater::ready_version)
    }

    fn restart_to_update(&mut self, cx: &mut Context<Self>) {
        if let Some(updater) = &self.updater {
            updater.reopen_after_install();
        }
        self.quit_app(cx);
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
        if let Some(msg) = self.store.take_settings_warning() {
            self.sticky_warning = Some(msg.into());
        }
        if let Some(err) = self.manager.take_cleanup_errors().into_iter().last() {
            self.status_banner = Some((err.into(), true, now));
        }
        self.rows = self.manager.snapshot();
        self.grab_packages = self.grabber.snapshot();
        self.rates.update(&self.rows, now);
        self.rebuild_visible();
    }

    fn rebuild_visible(&mut self) {
        self.visible_indices.clear();
        if matches!(self.section, NavSection::LinkGrabber | NavSection::Settings) {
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

    pub fn row(&self, id: DownloadId) -> Option<&DownloadSnapshot> {
        self.rows.iter().find(|r| r.id == id)
    }

    /// Rows of the current page: running and waiting ones first, then ended ones.
    pub fn visible_rows(&self) -> (Vec<usize>, Vec<usize>) {
        self.visible_indices
            .iter()
            .partition(|&&idx| !self.rows[idx].state.is_terminal())
    }

    pub fn row_at(&self, idx: usize) -> Option<&DownloadSnapshot> {
        self.rows.get(idx)
    }

    pub fn has_downloads(&self) -> bool {
        !self.rows.is_empty()
    }

    pub fn section(&self) -> NavSection {
        self.section
    }

    pub fn is_selected(&self, id: DownloadId) -> bool {
        self.inspector_open && self.selected_id == Some(id)
    }

    pub fn speed_of(&self, id: DownloadId) -> f64 {
        self.rates.speed_of(id)
    }

    pub fn eta_speed_of(&self, id: DownloadId) -> f64 {
        self.rates.eta_speed_of(id)
    }

    pub fn worker_speeds_of(&self, id: DownloadId) -> &[f64] {
        self.rates.worker_speeds_of(id)
    }

    /// The download shown in the details panel, if the panel is open.
    fn details_row(&self) -> Option<&DownloadSnapshot> {
        let on_list = !matches!(self.section, NavSection::LinkGrabber | NavSection::Settings);
        (on_list && self.inspector_open)
            .then(|| self.row(self.selected_id?))
            .flatten()
    }

    /// Width left for the page between the sidebar and the details panel.
    pub fn page_width(&self, window: &Window) -> f32 {
        let details = if self.details_row().is_some() {
            DETAILS_WIDTH
        } else {
            0.
        };
        f32::from(window.viewport_size().width) - SIDEBAR_WIDTH - details
    }

    pub fn set_status(
        &mut self,
        text: impl Into<SharedString>,
        is_err: bool,
        cx: &mut Context<Self>,
    ) {
        self.status_banner = Some((text.into(), is_err, Instant::now()));
        cx.notify();
    }

    pub fn select_section(&mut self, section: NavSection, cx: &mut Context<Self>) {
        self.section = section;
        self.rebuild_visible();
        cx.notify();
    }

    /// Selects a row and shows its details.
    pub fn select_row(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        self.selected_id = Some(id);
        self.inspector_open = true;
        cx.notify();
    }

    pub fn close_details(&mut self, cx: &mut Context<Self>) {
        self.inspector_open = false;
        cx.notify();
    }

    pub fn toggle_pause(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        let paused = self
            .row(id)
            .is_some_and(|r| r.state == DownloadState::Paused);
        let result = if paused {
            self.manager.resume(id)
        } else {
            self.manager.pause(id)
        };
        self.apply_action_result(result, cx);
    }

    pub fn cancel(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        let result = self.manager.cancel(id);
        self.apply_action_result(result, cx);
    }

    pub fn retry(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        let result = self.manager.retry(id);
        self.apply_action_result(result, cx);
    }

    pub fn show_in_folder(&mut self, id: DownloadId, cx: &mut Context<Self>) {
        match self.row(id).and_then(|r| r.output_path.clone()) {
            Some(path) if path.exists() => cx.reveal_path(&path),
            _ => self.set_status("The file is no longer in its folder", true, cx),
        }
    }

    pub fn list_layout(&self) -> ndownloader_core::store::ListLayout {
        self.settings.list_layout
    }

    /// Settings that differ from what the engine is running with.
    pub fn needs_restart(&self) -> bool {
        let (now, then) = (&self.settings, &self.started_with);
        now.max_active != then.max_active
            || now.threads_per_download != then.threads_per_download
            || now.force_http1 != then.force_http1
    }

    pub fn browser_connected(&self, browser: Browser) -> bool {
        match browser {
            Browser::Firefox => self.settings.firefox_connected,
            Browser::Chromium => self.settings.chromium_connected,
        }
    }

    pub fn browser_ping_count(&self, browser: Browser) -> u64 {
        match browser {
            Browser::Firefox => self.firefox_pings,
            Browser::Chromium => self.chromium_pings,
        }
    }

    fn set_browser_connected(&mut self, browser: Browser, on: bool, cx: &mut Context<Self>) {
        if self.browser_connected(browser) == on {
            return;
        }
        self.update_settings(
            |s| match browser {
                Browser::Firefox => s.firefox_connected = on,
                Browser::Chromium => s.chromium_connected = on,
            },
            cx,
        );
    }

    /// Does what the app can do to set up `browser`, then shows what is left.
    pub fn set_up_browser(
        shell: Entity<Self>,
        browser: Browser,
        window: &mut Window,
        cx: &mut App,
    ) {
        match browsers::set_up(browser) {
            Ok(steps) => {
                open_browser_dialog(shell, browser, steps, window, cx);
            }
            Err(msg) => shell.update(cx, |s, cx| s.set_status(msg, true, cx)),
        }
    }

    /// `name` is what the extension calls the browser it runs in.
    fn heard_from_browser(&mut self, name: &str, cx: &mut Context<Self>) {
        let browser = if name == "firefox" {
            self.firefox_pings += 1;
            Browser::Firefox
        } else {
            self.chromium_pings += 1;
            Browser::Chromium
        };
        self.set_browser_connected(browser, true, cx);
        cx.notify();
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

    /// Ticked links that Start would download: online and not filtered out.
    pub fn grabber_selection(&self) -> impl Iterator<Item = &GrabItem> {
        self.grab_packages
            .iter()
            .flat_map(|p| p.items.iter())
            .filter(|item| {
                item.selected
                    && !matches!(item.status, GrabStatus::Offline { .. })
                    && matches_grab_filter(item, &self.search_query, self.grab_category_filter)
            })
    }

    pub fn set_grab_category_filter(&mut self, cat: Option<Category>, cx: &mut Context<Self>) {
        self.grab_category_filter = cat;
        cx.notify();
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
        // On the LinkGrabber page the new links are already in view.
        if added > 0 && self.section != NavSection::LinkGrabber {
            self.set_status(
                format!("{} added to LinkGrabber", count_of(added, "link")),
                false,
                cx,
            );
        } else if added == 0 && switch_tab {
            self.set_status("Those links are already in LinkGrabber", false, cx);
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
        cx.notify();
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

    pub fn remove_offline_links(&mut self, cx: &mut Context<Self>) {
        self.remove_grab_items_where(|i| matches!(i.status, GrabStatus::Offline { .. }), cx);
    }

    pub fn remove_duplicate_links(&mut self, cx: &mut Context<Self>) {
        self.remove_grab_items_where(|i| i.duplicate != DuplicateStatus::None, cx);
    }

    fn remove_grab_items_where(&mut self, drop: fn(&GrabItem) -> bool, cx: &mut Context<Self>) {
        for item in self.grab_packages.iter().flat_map(|p| &p.items) {
            if drop(item) {
                self.grabber.remove_item(item.id);
            }
        }
        self.grab_packages = self.grabber.snapshot();
        cx.notify();
    }

    pub fn clear_grabber(&mut self, cx: &mut Context<Self>) {
        self.grabber.clear();
        self.grab_packages.clear();
        cx.notify();
    }

    pub fn start_grabbed_downloads(&mut self, start_paused: bool, cx: &mut Context<Self>) {
        let query = self.search_query.clone();
        let cat_filter = self.grab_category_filter;
        match self.grabber.start_selected_where(start_paused, |item| {
            matches_grab_filter(item, &query, cat_filter)
        }) {
            Ok(0) => self.set_status("No links are ticked", false, cx),
            Ok(n) => {
                self.section = NavSection::AllDownloads;
                self.refresh_snapshot(Instant::now());
                let verb = if start_paused {
                    "added, paused"
                } else {
                    "added"
                };
                self.set_status(format!("{} {verb}", count_of(n, "download")), false, cx);
            }
            Err(err) => self.set_status(format!("Failed to start links: {err}"), true, cx),
        }
    }

    /// Changes settings, applies what can change while running, and saves them.
    pub fn update_settings(&mut self, edit: impl FnOnce(&mut AppSettings), cx: &mut Context<Self>) {
        edit(&mut self.settings);
        self.manager
            .set_global_speed_limit_bps(self.settings.global_speed_limit_bps);
        self.minimize_to_tray
            .store(self.settings.minimize_to_tray, Ordering::Relaxed);
        if let Err(err) = self.store.save_settings(&self.settings) {
            self.set_status(format!("Settings were not saved: {err}"), true, cx);
        }
        cx.notify();
    }

    pub fn set_theme(
        &mut self,
        theme: ndownloader_core::store::ThemeChoice,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(|s| s.theme = theme, cx);
        apply_theme(theme, cx);
    }

    /// Speed limit of one download, or of all of them together for `None`.
    pub fn speed_limit_bps(&self, id: Option<DownloadId>) -> u64 {
        match id {
            Some(id) => self.row(id).map_or(0, |r| r.speed_limit_bps),
            None => self.settings.global_speed_limit_bps,
        }
    }

    pub fn set_speed_limit(&mut self, id: Option<DownloadId>, bps: u64, cx: &mut Context<Self>) {
        match id {
            Some(id) => {
                let result = self.manager.set_download_speed_limit_bps(id, bps);
                self.apply_action_result(result, cx);
            }
            None => self.update_settings(|s| s.global_speed_limit_bps = bps, cx),
        }
    }

    pub fn enqueue_requests(
        &mut self,
        requests: Vec<RequestSpec>,
        dir: PathBuf,
        category: Option<Category>,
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
            // Known from the link already, so the queue shows the right type
            // before the server answers. Otherwise the engine picks it later.
            let guessed = req
                .suggested_filename
                .clone()
                .or_else(|| name_from_url(&req.url))
                .map(|name| Category::from_filename(&name))
                .filter(|&c| c != Category::General);
            let mut opts = AddOptions::new(req, dir.clone());
            opts.category = category.or(guessed);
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
            self.set_status(format!("{} paused", count_of(count, "download")), false, cx);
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
            self.set_status(
                format!("{} resumed", count_of(count, "download")),
                false,
                cx,
            );
        } else {
            self.set_status("Nothing paused to resume", false, cx);
        }
    }

    pub fn remove_download(&mut self, id: DownloadId, delete_files: bool, cx: &mut Context<Self>) {
        let result = self.manager.remove(id, delete_files);
        self.apply_action_result(result, cx);
    }

    /// Success shows in the list itself, so only failures need words.
    fn apply_action_result(&mut self, result: Result<(), CoreError>, cx: &mut Context<Self>) {
        self.refresh_snapshot(Instant::now());
        if let Err(err) = result {
            self.set_status(err.to_string(), true, cx);
        }
        cx.notify();
    }

    fn count_section(&self, section: NavSection) -> usize {
        if section == NavSection::LinkGrabber {
            return self.grabber_total_count();
        }
        self.rows
            .iter()
            .filter(|r| matches_section(r, section))
            .count()
    }

    fn render_nav_item(
        &self,
        section: NavSection,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = self.section == section;
        let count = self.count_section(section);
        let raise = p.raise;

        h_flex()
            .id(section.id())
            .test_support()
            .h(px(34.))
            .px(px(10.))
            .gap(px(10.))
            .rounded(px(8.))
            .cursor_pointer()
            .text_color(p.fg2)
            .hover(move |s| s.bg(raise))
            .when(selected, |s| {
                s.bg(p.raise)
                    .text_color(p.fg)
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
            })
            .on_click(cx.listener(move |this, _, _, cx| this.select_section(section, cx)))
            .child(icon(section.icon(), if selected { p.fg } else { p.fg3 }))
            .child(div().flex_1().child(section.title()))
            .when(count > 0, |s| {
                s.child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui_kit::FontWeight::NORMAL)
                        .text_color(p.fg3)
                        .child(count.to_string()),
                )
            })
    }

    fn render_sidebar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let total_speed: f64 = self
            .rows
            .iter()
            .filter(|r| r.state == DownloadState::Running)
            .map(|r| self.rates.speed_of(r.id))
            .sum();
        let rate = human_rate(total_speed);
        let (figure, unit) = rate.split_once(' ').unwrap_or((&rate, ""));
        let limit = self.settings.global_speed_limit_bps;
        let limit_label = if limit > 0 {
            format!("Limit {}", human_rate(limit as f64))
        } else {
            "No speed limit".to_string()
        };
        let raise = p.raise;
        // macOS draws its window buttons over this corner.
        let brand_left = if cfg!(target_os = "macos") { 84. } else { 22. };

        v_flex()
            .id("sidebar")
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(p.side)
            .border_r_1()
            .border_color(p.line)
            .child(
                TitleBar::new()
                    .window_controls(false)
                    .h(px(BAR_HEIGHT))
                    .pl(px(brand_left))
                    .border_b_0()
                    .bg(p.side)
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .text_size(px(15.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(arrow_mark(p))
                            .child("ndownloader"),
                    ),
            )
            .child(
                v_flex()
                    .id("nav")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(12.))
                    .pt(px(8.))
                    .gap(px(2.))
                    .children(
                        [
                            NavSection::AllDownloads,
                            NavSection::Active,
                            NavSection::Completed,
                            NavSection::LinkGrabber,
                        ]
                        .map(|section| self.render_nav_item(section, p, cx)),
                    )
                    .child(
                        div()
                            .px(px(10.))
                            .pt(px(22.))
                            .pb(px(6.))
                            .text_size(px(12.))
                            .text_color(p.fg3)
                            .child("File types"),
                    )
                    .children(
                        Category::ALL
                            .map(|cat| self.render_nav_item(NavSection::Category(cat), p, cx)),
                    ),
            )
            .child(
                v_flex()
                    .flex_shrink_0()
                    .p(px(12.))
                    .gap(px(2.))
                    .children(self.update_ready().map(|version| {
                        Button::new("update-btn")
                            .outline()
                            .w_full()
                            .h(px(36.))
                            .mb(px(14.))
                            .icon(icon(IconName::RotateCw, p.accent))
                            .label("Restart to update")
                            .tooltip(format!(
                                "Version {version} is ready. Running downloads are paused"
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.restart_to_update(cx)))
                    }))
                    .child(
                        v_flex()
                            .px(px(10.))
                            .pb(px(12.))
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.fg3)
                                    .child("Total speed"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(22.))
                                            .line_height(px(28.))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .child(figure.to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(p.fg2)
                                            .child(unit.to_string()),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .id("speed-cap-btn")
                            .test_support()
                            .h(px(34.))
                            .px(px(10.))
                            .gap(px(10.))
                            .rounded(px(8.))
                            .cursor_pointer()
                            .text_color(p.fg2)
                            .hover(move |s| s.bg(raise))
                            .on_click(on_click_open(cx, |shell, window, cx| {
                                open_speed_limit_dialog(shell, None, window, cx);
                            }))
                            .child(icon(IconName::Gauge, p.fg3))
                            .child(limit_label),
                    )
                    .child(
                        h_flex()
                            .gap(px(4.))
                            .child(div().flex_1().child(self.render_nav_item(
                                NavSection::Settings,
                                p,
                                cx,
                            )))
                            // Closing may only hide the window, and some Linux desktops
                            // show no tray icon to quit from.
                            .child(
                                Button::new("quit-btn")
                                    .ghost()
                                    .icon(icon(IconName::Power, p.fg3))
                                    .tooltip("Quit ndownloader")
                                    .on_click(cx.listener(|this, _, _, cx| this.quit_app(cx))),
                            ),
                    ),
            )
    }

    fn render_top_bar(
        &self,
        p: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let left = if self.section == NavSection::Settings {
            page_title("Settings").into_any_element()
        } else {
            // `occlude` keeps presses on controls from dragging the window.
            div()
                .occlude()
                .w(px(280.))
                .child(
                    Input::new(&self.search_input)
                        .h(px(34.))
                        .prefix(icon(IconName::Search, p.fg3))
                        .suffix(keycap("F").text_color(p.fg3))
                        .cleanable(true),
                )
                .into_any_element()
        };
        let actions = match self.section {
            NavSection::Settings => None,
            NavSection::LinkGrabber => Some(self.render_grabber_actions(p, cx).into_any_element()),
            _ => Some(self.render_download_actions(p, cx).into_any_element()),
        };

        // Without window buttons at this end, line up with the page below.
        let draws_buttons = cfg!(target_os = "windows")
            || matches!(window.window_decorations(), Decorations::Client { .. });
        let right = if draws_buttons { 12. } else { 24. };

        TitleBar::new()
            .h(px(BAR_HEIGHT))
            .pl(px(24.))
            .bg(p.bg)
            .border_color(p.line)
            .on_close_window(cx.listener(|this, _, window, _| {
                // The Linux button skips `on_window_should_close`.
                if this.keeps_running_when_closed() {
                    hide_to_tray(window);
                } else {
                    window.remove_window();
                }
            }))
            .child(left)
            .child(
                h_flex()
                    .occlude()
                    .gap(px(8.))
                    .pr(px(right))
                    .children(actions),
            )
    }

    fn keeps_running_when_closed(&self) -> bool {
        self.tray.is_some()
            && self.minimize_to_tray.load(Ordering::Relaxed)
            && !self.force_quit.load(Ordering::Relaxed)
    }

    fn render_download_actions(
        &self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let can_pause = self
            .rows
            .iter()
            .any(|r| !r.state.is_terminal() && r.state != DownloadState::Paused);
        let can_resume = self.rows.iter().any(|r| r.state == DownloadState::Paused);
        let add = Button::new("add-url")
            .h(px(34.))
            .icon(icon(
                IconName::Plus,
                if self.has_downloads() { p.bg } else { p.fg2 },
            ))
            .label("Add download")
            .child(keycap("N"))
            .on_click(on_click_open(cx, |shell, window, cx| {
                open_add_dialog(shell, String::new(), window, cx);
            }));

        h_flex()
            .gap(px(8.))
            .when(can_pause, |s| {
                s.child(
                    Button::new("action-pause-all")
                        .ghost()
                        .h(px(34.))
                        .icon(icon(IconName::Pause, p.fg2))
                        .label("Pause all")
                        .on_click(cx.listener(|this, _, _, cx| this.pause_all(cx))),
                )
            })
            .when(can_resume, |s| {
                s.child(
                    Button::new("action-resume-all")
                        .ghost()
                        .h(px(34.))
                        .icon(icon(IconName::Play, p.fg2))
                        .label("Resume all")
                        .on_click(cx.listener(|this, _, _, cx| this.resume_all(cx))),
                )
            })
            // The empty page has its own main button.
            .child(if self.has_downloads() {
                add.primary()
            } else {
                add.outline()
            })
    }

    fn render_grabber_actions(
        &self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        h_flex()
            .gap(px(20.))
            .child(
                h_flex()
                    .gap(px(10.))
                    .text_color(p.fg2)
                    .child("Watch clipboard")
                    .child(
                        Switch::new("grab-clipboard-toggle")
                            .checked(self.settings.clipboard_monitor)
                            .color(p.accent)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                let on = *on;
                                this.update_settings(|s| s.clipboard_monitor = on, cx);
                            })),
                    ),
            )
            .child(
                Button::new("grab-paste-btn")
                    .outline()
                    .h(px(34.))
                    .icon(icon(IconName::Clipboard, p.fg2))
                    .label("Paste links")
                    .child(keycap("V"))
                    .on_click(on_click_open(cx, Self::paste_links)),
            )
    }

    fn render_status(
        &self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if self.sticky_warning.is_none() && self.status_banner.is_none() {
            return None;
        }
        let sticky = self.sticky_warning.as_ref().map(|text| {
            h_flex()
                .id("status-banner")
                .aria_label(text.clone())
                .test_support()
                .items_center()
                .max_w(px(560.))
                .px(px(14.))
                .py(px(10.))
                .gap(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(p.line)
                .bg(p.raise)
                .text_color(p.bad)
                .child(icon(IconName::TriangleAlert, p.bad))
                .child(div().min_w_0().child(text.clone()))
                .child(
                    Button::new("status-banner-close")
                        .ghost()
                        .icon(icon(IconName::X, p.fg2))
                        .tooltip("Dismiss")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sticky_warning = None;
                            cx.notify();
                        })),
                )
        });
        let toast = self.status_banner.as_ref().map(|(text, is_err, _)| {
            let text_color = if *is_err { p.bad } else { p.fg };
            h_flex()
                .id("status-toast")
                .aria_label(text.clone())
                .test_support()
                .items_center()
                .max_w(px(560.))
                .px(px(14.))
                .py(px(10.))
                .gap(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(p.line)
                .bg(p.raise)
                .text_color(text_color)
                .when(*is_err, |s| s.child(icon(IconName::TriangleAlert, p.bad)))
                .child(div().min_w_0().child(text.clone()))
        });
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(if self.section == NavSection::LinkGrabber {
                    80.
                } else {
                    24.
                }))
                .flex()
                .justify_center()
                .px(px(24.))
                .child(
                    v_flex()
                        .items_center()
                        .gap(px(8.))
                        .children(sticky)
                        .children(toast),
                ),
        )
    }
}

/// Click handler for opening dialogs. They read the shell, which would panic
/// inside `cx.listener` because that already has it borrowed.
pub fn on_click_open(
    cx: &Context<AppShell>,
    open: impl Fn(Entity<AppShell>, &mut Window, &mut App) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let shell = cx.entity();
    move |_, window, cx| open(shell.clone(), window, cx)
}

/// Heading at the top of a page.
pub fn page_title(text: &'static str) -> gpui_kit::Div {
    div()
        .text_size(px(20.))
        .line_height(px(28.))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .child(text)
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        let page = match self.section {
            NavSection::LinkGrabber => render_grabber(self, &p, cx).into_any_element(),
            NavSection::Settings => render_settings(self, &p, cx).into_any_element(),
            _ => render_downloads(self, &p, window, cx).into_any_element(),
        };
        let details = self
            .details_row()
            .cloned()
            .map(|row| render_details(self, &row, &p, cx).w(px(DETAILS_WIDTH)));

        div()
            .flex()
            .size_full()
            .bg(p.bg)
            .text_color(p.fg)
            .text_size(px(14.))
            .line_height(px(20.))
            // Digits of one width, so changing numbers do not jitter.
            .font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
            .child(self.render_sidebar(&p, cx))
            .child(
                v_flex()
                    .id("main")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.render_top_bar(&p, window, cx))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .child(
                                v_flex()
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .child(page)
                                    .children(self.render_status(&p, cx)),
                            )
                            .children(details),
                    ),
            )
    }
}

fn matches_section(row: &DownloadSnapshot, section: NavSection) -> bool {
    match section {
        NavSection::AllDownloads => true,
        NavSection::Active => !row.state.is_terminal(),
        NavSection::Completed => row.state == DownloadState::Done,
        NavSection::LinkGrabber | NavSection::Settings => false,
        NavSection::Category(cat) => row.category == cat,
    }
}

#[cfg(test)]
mod tests {
    use super::{AppShell, NavSection};
    use crate::browsers::Browser;
    use gpui_kit::base::Root;
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, ClipboardItem, Entity, TestAppContext, px, size};
    use ndownloader_core::grabber::LinkGrabber;
    use ndownloader_core::manager::{AddOptions, Manager, ManagerOptions};
    use ndownloader_core::store::{AppSettings, ListLayout, Store, ThemeChoice};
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
    fn sidebar_navigation_and_theme_choice_work(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let store_check = store.clone();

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

            window.click("nav-settings", cx);
            window.click("settings-theme-light", cx);
            assert!(!cx.theme().is_dark());
            window.click("settings-theme-dark", cx);
            assert!(cx.theme().is_dark());
            assert_eq!(
                store_check.load_settings().unwrap().theme,
                ThemeChoice::Dark
            );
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
            window.click("cancel-confirm", cx);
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

            // Open the Add dialog (links field has focus), type a link, and add it paused.
            window.click("add-url", cx);
            window.input("https://example.com/release.tar.zst", cx);
            window.click("add-paused", cx);

            let snaps = mgr_check.snapshot();
            assert_eq!(snaps.len(), 1);
            assert_eq!(snaps[0].request.url, "https://example.com/release.tar.zst");
            assert_eq!(snaps[0].state, DownloadState::Paused);
            assert_eq!(shell.read(cx).selected_id, Some(snaps[0].id));

            // Clicking a row opens its details, and they can be closed again.
            let row = format!("download-row-{}", snaps[0].id.0);
            window.click(gpui_kit::ElementId::Name(row.clone().into()), cx);
            assert!(shell.read(cx).inspector_open);
            window.click("close-inspector", cx);
            assert!(!shell.read(cx).inspector_open);

            // One download can have its own limit, set from the details.
            window.click(gpui_kit::ElementId::Name(row.into()), cx);
            window.click("details-speed-limit", cx);
            window.click("speed-512k", cx);
            window.click("speed-apply", cx);
            assert_eq!(mgr_check.snapshot()[0].speed_limit_bps, 512 * 1024);
            assert_eq!(mgr_check.global_speed_limit_bps(), 0);

            // Open the shared speed limit dialog and pick the 1 MiB/s preset.
            window.click("speed-cap-btn", cx);
            window.click("speed-1m", cx);
            window.click("speed-apply", cx);
            assert_eq!(mgr_check.global_speed_limit_bps(), 1024 * 1024);
            assert_eq!(
                store_check.load_settings().unwrap().global_speed_limit_bps,
                1024 * 1024
            );

            // Settings are saved as soon as they change.
            window.click("nav-settings", cx);
            window.click("settings-force-http1", cx);
            window.click("settings-minimize-tray", cx);
            window.click("settings-folder", cx);
            window.click("folder-save", cx);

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

            // A browser counts as set up only once its extension has been in touch.
            assert!(!shell.read(cx).browser_connected(Browser::Chromium));
            AppShell::handle_ipc_request(
                &shell,
                ndownloader_ipc::IpcRequest::Ping {
                    browser: Some("chromium".into()),
                },
                window,
                cx,
            );
            assert!(shell.read(cx).browser_connected(Browser::Chromium));
            assert!(!shell.read(cx).browser_connected(Browser::Firefox));
            assert!(store_check.load_settings().unwrap().chromium_connected);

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
            window.click("add-paused", cx);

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
            window.click("add-paused", cx);

            // First link was added; dialog stayed open with only the two remaining links.
            let first_pass = mgr_check.snapshot();
            assert_eq!(first_pass.len(), 1);
            assert_eq!(first_pass[0].request.url, "https://a.example/one.zip");

            // Drop trigger and click again -> adds remaining 2 with no duplicates.
            conn.execute_batch("DROP TRIGGER fail_second_add;").unwrap();
            window.click("add-paused", cx);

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
            assert_eq!(shell.read(cx).grabber_selection().count(), 1);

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

    #[gpui_kit::test]
    fn list_starts_roomy_and_the_switch_to_compact_is_saved(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let store_check = store.clone();
        let mut opts = AddOptions::new(
            RequestSpec::new("https://example.com/movie.mkv"),
            PathBuf::from("/tmp"),
        );
        opts.start_paused = true;
        let id = manager.add(opts).unwrap();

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
            assert_eq!(shell.read(cx).list_layout(), ListLayout::Roomy);

            window.click("layout-compact", cx);
            assert_eq!(
                store_check.load_settings().unwrap().list_layout,
                ListLayout::Compact
            );

            // Rows still work in the table.
            window.click(
                gpui_kit::ElementId::Name(format!("download-row-{}", id.0).into()),
                cx,
            );
            assert!(shell.read(cx).is_selected(id));
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn paste_shortcut_opens_the_add_dialog_with_the_copied_link(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let mgr_check = manager.clone();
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
            Root::new(view, window, cx)
        });

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            cx.write_to_clipboard(ClipboardItem::new_string(
                "see https://example.com/a.zip".into(),
            ));
            let paste = if cfg!(target_os = "macos") {
                "cmd-v"
            } else {
                "ctrl-v"
            };
            window.press(paste, cx);
        })
        .expect("window update succeeded");
        // The shortcut opens the dialog once the key press is over.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("add-paused", cx);
            assert_eq!(
                mgr_check.snapshot()[0].request.url,
                "https://example.com/a.zip"
            );
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn resume_all_is_shown_alongside_pause_all_and_find_skips_settings_and_stepper_clamps(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (manager, grabber, store) = test_manager();
        let mgr_check = manager.clone();

        // One active/queued download and one paused download.
        let active_id = manager
            .add(AddOptions::new(
                RequestSpec::new("https://example.com/active.bin"),
                PathBuf::from("/tmp"),
            ))
            .unwrap();
        let mut paused_opts = AddOptions::new(
            RequestSpec::new("https://example.com/paused.bin"),
            PathBuf::from("/tmp"),
        );
        paused_opts.start_paused = true;
        let paused_id = manager.add(paused_opts).unwrap();

        let initial_settings = AppSettings {
            threads_per_download: 64, // out of 1..=32 range
            ..AppSettings::default()
        };
        store.save_settings(&initial_settings).unwrap();

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1160.), px(720.)), |window, cx| {
            let view = cx.new(|cx| {
                AppShell::new(
                    manager,
                    grabber,
                    None,
                    store,
                    initial_settings,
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
            // Both Pause all and Resume all should be present; clicking Resume all
            // resumes the paused row while leaving the queued row intact.
            window.click("action-resume-all", cx);
            let snaps = mgr_check.snapshot();
            assert_eq!(
                snaps.iter().find(|r| r.id == active_id).unwrap().state,
                DownloadState::Queued
            );
            assert_eq!(
                snaps.iter().find(|r| r.id == paused_id).unwrap().state,
                DownloadState::Queued
            );

            // Switch to Settings: Ctrl+F / Cmd+F must not focus the unmounted search box.
            shell.update(cx, |s, cx| s.select_section(NavSection::Settings, cx));
            window.render_frame(cx);
            let find = if cfg!(target_os = "macos") {
                "cmd-f"
            } else {
                "ctrl-f"
            };
            window.press(find, cx);
            use gpui_kit::Focusable as _;
            let search_focused = shell
                .read(cx)
                .search_input
                .focus_handle(cx)
                .is_focused(window);
            assert!(
                !search_focused,
                "FindInList must not focus unmounted search input on Settings"
            );

            // Out-of-range stepper value (64) must not lock `-`; clicking `-` clamps to 32.
            window.click("settings-threads-less", cx);
            assert_eq!(shell.read(cx).settings().threads_per_download, 32);

            // Re-opening setup for an already-connected browser keeps Settings connected
            // while showing "Waiting for the extension" until a fresh ping arrives.
            AppShell::handle_ipc_request(
                &shell,
                ndownloader_ipc::IpcRequest::Ping {
                    browser: Some("firefox".into()),
                },
                window,
                cx,
            );
            assert!(shell.read(cx).browser_connected(Browser::Firefox));

            super::open_browser_dialog(shell.clone(), Browser::Firefox, Vec::new(), window, cx);
            window.render_frame(cx);
            assert!(
                shell.read(cx).browser_connected(Browser::Firefox),
                "re-opening browser setup must not wipe the saved connected flag"
            );
            assert_eq!(
                window.find("browser-dialog-status").label(),
                Some("Waiting for the extension"),
                "re-opened dialog must show waiting text until a new ping arrives"
            );

            AppShell::handle_ipc_request(
                &shell,
                ndownloader_ipc::IpcRequest::Ping {
                    browser: Some("firefox".into()),
                },
                window,
                cx,
            );
            window.render_frame(cx);
            assert_eq!(
                window.find("browser-dialog-status").label(),
                Some("Connected"),
                "dialog must switch to Connected after a fresh ping arrives"
            );
        })
        .expect("window update succeeded");
    }

    #[gpui_kit::test]
    fn unreadable_settings_shows_banner_and_still_allows_saving(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.sqlite");
        let store = Store::open(&db_path).unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('app_settings', '{broken json')",
                [],
            )
            .unwrap();
        }
        let settings = store.load_settings().unwrap();
        let manager = Manager::new(ManagerOptions::with_store(store.clone())).unwrap();
        let grabber = LinkGrabber::new(manager.clone());
        let store_check = store.clone();

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1100.), px(680.)), |window, cx| {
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
            // Reset warning stays visible past STATUS_LIFE and survives transient status toasts.
            shell.update(cx, |s, cx| {
                s.set_status("Transient error toast", true, cx);
                s.refresh_snapshot(Instant::now() + std::time::Duration::from_secs(60));
                cx.notify();
            });
            window.render_frame(cx);
            let banner_node = window.find("status-banner");
            let banner = banner_node
                .label()
                .expect("expected warning banner for reset settings");
            assert!(
                banner.contains("reset to defaults"),
                "unexpected banner text: {banner}"
            );
            assert!(
                shell.read(cx).status_banner.is_none(),
                "transient toast should expire after STATUS_LIFE while sticky warning stays"
            );

            // A fresh transient toast renders alongside the sticky warning without clearing it.
            shell.update(cx, |s, cx| {
                s.set_status("Nothing running to pause", false, cx)
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("status-toast").label(),
                Some("Nothing running to pause")
            );
            assert!(
                window
                    .find("status-banner")
                    .label()
                    .is_some_and(|t| t.contains("reset to defaults"))
            );

            window.click("status-banner-close", cx);
            assert!(
                shell.read(cx).sticky_warning.is_none(),
                "clicking dismiss must clear the sticky warning banner"
            );

            shell.update(cx, |s, cx| s.update_settings(|s| s.max_active = 5, cx));
            assert_eq!(store_check.load_settings().unwrap().max_active, 5);
        })
        .expect("window update succeeded");
    }
}
