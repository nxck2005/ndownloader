//! Modal dialogs: Add URL, Global Speed Limit, and Remove Confirmation.

use crate::app::AppShell;
use crate::format::{display_name, human_rate};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::{
    AppContext as _, Entity, Focusable as _, ParentElement as _, Styled as _, Window, div, px,
};
use ndownloader_core::grabber::extract_urls;
use ndownloader_core::probe::same_origin;
use ndownloader_core::store::{AppSettings, home_dir};
use ndownloader_core::{DownloadSnapshot, PackageId, RequestSpec};
use ndownloader_ipc::BrowserCapture;
use ndownloader_ipc::install::{install_manifests, sibling_host_binary};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

/// Splits user-pasted text into valid `http://` / `https://` URLs.
pub fn parse_urls(raw: &str) -> Result<Vec<String>, String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    if tokens.is_empty() {
        return Err("Enter at least one http:// or https:// URL.".to_string());
    }

    for url in &tokens {
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return Err(format!("Unsupported URL scheme: {url}"));
        }
    }
    Ok(tokens)
}

/// Expands a leading `~` / `~/` to the user's home directory and requires an
/// absolute path so typing `~/Videos` works and relative paths don't silently
/// save into an unexpected working directory.
pub fn resolve_folder_input(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Folder path cannot be empty.".to_string());
    }

    let path = if trimmed == "~" {
        home_dir().ok_or_else(|| "Could not determine home directory for '~'.".to_string())?
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home =
            home_dir().ok_or_else(|| "Could not determine home directory for '~'.".to_string())?;
        if rest.is_empty() {
            home
        } else {
            home.join(rest)
        }
    } else if trimmed.starts_with('~') {
        return Err("Only '~/' (your home folder) is supported.".to_string());
    } else {
        PathBuf::from(trimmed)
    };

    if !path.is_absolute() {
        return Err("Folder path must be absolute (or start with ~/ ).".to_string());
    }
    Ok(path)
}

/// Builds `RequestSpec`s from the Add URL dialog inputs.
///
/// Captured cookies are attached only when the submitted URL has the same
/// origin (scheme, host, and port) as `capture.url` so editing the URL to a
/// different site never leaks captured cookies.
pub fn build_requests_from_dialog(
    urls: Vec<String>,
    suggested_filename: Option<String>,
    capture: Option<&BrowserCapture>,
) -> Vec<RequestSpec> {
    let single = urls.len() == 1;
    urls.into_iter()
        .map(|url| {
            let mut spec = RequestSpec::new(url);
            if single {
                spec.suggested_filename = suggested_filename.clone();
                if let Some(cap) = capture {
                    spec.referer = cap.referer.clone();
                    spec.user_agent = cap.user_agent.clone();
                    if same_origin(&cap.url, &spec.url) {
                        spec.cookies = cap.cookies.clone();
                    }
                }
            }
            spec
        })
        .collect()
}

/// Opens the IDM-style Add URL modal dialog.
pub fn open_add_url_dialog(
    shell: Entity<AppShell>,
    default_dir: String,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    open_add_url_dialog_with_capture(shell, default_dir, None, window, cx);
}

/// Opens the Add URL modal dialog optionally pre-filled from a browser download
/// capture (carrying filename, cookies, `Referer`, and `User-Agent`).
pub fn open_add_url_dialog_with_capture(
    shell: Entity<AppShell>,
    default_dir: String,
    capture: Option<BrowserCapture>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let initial_url = capture.as_ref().map(|c| c.url.clone()).unwrap_or_default();
    let initial_filename = capture
        .as_ref()
        .and_then(|c| c.suggested_filename.clone())
        .unwrap_or_default();
    let capture_note = capture.as_ref().map(browser_capture_summary);
    let title = if capture.is_some() {
        "Browser Download"
    } else {
        "Add Download"
    };

    let url_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(initial_url)
            .placeholder("https://example.com/file.iso (space-separated for batch)")
    });
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(default_dir));
    let filename_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(initial_filename)
            .placeholder("Auto-detect from server")
    });
    let start_paused = Rc::new(Cell::new(false));
    let error_msg: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let initial_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            url_input.focus_handle(cx).focus(window, cx);
        }

        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let danger = theme.danger;

        let url_in = url_input.clone();
        let dir_in = dir_input.clone();
        let file_in = filename_input.clone();
        let paused_flag = start_paused.clone();
        let paused_ok = start_paused.clone();
        let err_view = error_msg.clone();
        let err_ok = error_msg.clone();
        let shell_ok = shell.clone();
        let capture_ok = capture.clone();
        let current_err = err_view.borrow().clone();

        dialog
            .title(title)
            .w(px(520.))
            .child(
                v_flex()
                    .gap_3()
                    .children(
                        capture_note
                            .clone()
                            .map(|note| div().text_xs().text_color(muted_fg).child(note)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted_fg).child("URL(s)"))
                            .child(Input::new(&url_input).id("add-url-input")),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted_fg).child("Save to folder"))
                            .child(Input::new(&dir_input).id("add-dir-input")),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("Filename override (optional, single URL)"),
                            )
                            .child(Input::new(&filename_input).id("add-filename-input")),
                    )
                    .child(
                        Checkbox::new("add-start-paused")
                            .label("Add paused (start later)")
                            .checked(paused_flag.get())
                            .on_click(move |checked, _, _| {
                                paused_flag.set(*checked);
                            }),
                    )
                    .children(
                        current_err
                            .map(|e| div().text_xs().text_color(danger).child(format!("! {e}"))),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().child(Button::new("add-cancel").ghost().label("Cancel")),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("add-confirm").primary().label("Download")),
                    ),
            )
            .on_ok(move |_, window, cx| {
                let raw_urls = url_in.read(cx).value().to_string();
                let urls = match parse_urls(&raw_urls) {
                    Ok(u) => u,
                    Err(msg) => {
                        *err_ok.borrow_mut() = Some(msg);
                        return false;
                    }
                };
                let dir_str = dir_in.read(cx).value().to_string();
                let dir = if dir_str.trim().is_empty() {
                    shell_ok.read(cx).settings().default_dir.clone()
                } else {
                    match resolve_folder_input(&dir_str) {
                        Ok(p) => p,
                        Err(msg) => {
                            *err_ok.borrow_mut() = Some(msg);
                            return false;
                        }
                    }
                };
                let suggested = file_in.read(cx).value().trim().to_string();
                let suggested_opt = (!suggested.is_empty()).then_some(suggested);

                let specs = build_requests_from_dialog(urls, suggested_opt, capture_ok.as_ref());
                let outcome = shell_ok.update(cx, |s, cx| {
                    s.enqueue_requests(specs, dir, paused_ok.get(), cx)
                });
                if let Some(err) = outcome.error {
                    let remaining_text = outcome.remaining.join(" ");
                    url_in.update(cx, |input, cx| {
                        input.set_value(remaining_text, window, cx);
                    });
                    *err_ok.borrow_mut() = Some(format!(
                        "Added {}, {} not added: {err}",
                        outcome.added,
                        outcome.remaining.len()
                    ));
                    return false;
                }

                *err_ok.borrow_mut() = None;
                true
            })
    });
}

fn browser_capture_summary(cap: &BrowserCapture) -> String {
    let mut parts = Vec::new();
    if let Some(browser) = &cap.browser
        && !browser.trim().is_empty()
    {
        parts.push(format!("Captured from {browser}"));
    } else {
        parts.push("Captured from browser".to_string());
    }
    let mut extras = Vec::new();
    if cap.cookies.as_deref().is_some_and(|s| !s.is_empty()) {
        extras.push("cookies");
    }
    if cap.referer.as_deref().is_some_and(|s| !s.is_empty()) {
        extras.push("Referer");
    }
    if cap.user_agent.as_deref().is_some_and(|s| !s.is_empty()) {
        extras.push("User-Agent");
    }
    if !extras.is_empty() {
        parts.push(format!("{} attached", extras.join(", ")));
    }
    parts.join(" · ")
}

const SPEED_PRESETS: [(&str, &str, u64); 5] = [
    ("speed-unlimited", "Unlimited", 0),
    ("speed-512k", "512 KiB/s", 512 * 1024),
    ("speed-1m", "1 MiB/s", 1024 * 1024),
    ("speed-5m", "5 MiB/s", 5 * 1024 * 1024),
    ("speed-10m", "10 MiB/s", 10 * 1024 * 1024),
];

/// Opens the Global Speed Limit dialog with quick presets and a custom KiB/s box.
pub fn open_speed_limit_dialog(
    shell: Entity<AppShell>,
    current_bps: u64,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let initial_kib = if current_bps > 0 {
        (current_bps / 1024).to_string()
    } else {
        String::new()
    };

    let kib_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(initial_kib)
            .placeholder("0 or empty = unlimited")
    });
    let error_msg: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let danger = theme.danger;
        let active_bps = shell.read(cx).global_speed_limit_bps();

        let kib_ok = kib_input.clone();
        let err_ok = error_msg.clone();
        let shell_ok = shell.clone();
        let current_err = error_msg.borrow().clone();

        let mut presets = h_flex().gap_1p5().flex_wrap();
        for (btn_id, label, bps) in SPEED_PRESETS {
            let kib_preset = kib_input.clone();
            let shell_preset = shell.clone();
            let is_active = active_bps == bps;
            let mut btn = Button::new(btn_id).small().label(label);
            if is_active {
                btn = btn.primary();
            } else {
                btn = btn.ghost();
            }
            presets = presets.child(btn.on_click(move |_, window, cx| {
                let txt = if bps == 0 {
                    String::new()
                } else {
                    (bps / 1024).to_string()
                };
                kib_preset.update(cx, |input, cx| input.set_value(txt, window, cx));
                shell_preset.update(cx, |s, cx| s.set_global_speed_limit(bps, cx));
            }));
        }

        let current_label = if active_bps > 0 {
            format!("Current limit: {}", human_rate(active_bps as f64))
        } else {
            "Current limit: Unlimited".to_string()
        };

        dialog
            .title("Global Speed Limit")
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_xs().text_color(muted_fg).child(current_label))
                    .child(presets)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("Custom cap (KiB/s)"),
                            )
                            .child(Input::new(&kib_input).id("speed-kib-input")),
                    )
                    .children(
                        current_err
                            .map(|e| div().text_xs().text_color(danger).child(format!("! {e}"))),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().child(Button::new("speed-close").ghost().label("Close")),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("speed-apply").primary().label("Apply")),
                    ),
            )
            .on_ok(move |_, _, cx| {
                let raw = kib_ok.read(cx).value().trim().to_string();
                let bps = if raw.is_empty() {
                    0
                } else {
                    match raw.parse::<u64>() {
                        Ok(kib) => kib.saturating_mul(1024),
                        Err(_) => {
                            *err_ok.borrow_mut() =
                                Some("Enter a whole number in KiB/s (or leave empty).".to_string());
                            return false;
                        }
                    }
                };
                *err_ok.borrow_mut() = None;
                shell_ok.update(cx, |s, cx| s.set_global_speed_limit(bps, cx));
                true
            })
    });
}

/// Opens a confirmation dialog letting the user remove only the queue entry or
/// also delete `.ndpart` / downloaded files from disk.
pub fn open_remove_dialog(
    shell: Entity<AppShell>,
    row: DownloadSnapshot,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let delete_files = Rc::new(Cell::new(false));
    let name = display_name(&row);
    let id = row.id;

    window.open_dialog(cx, move |dialog, _, cx| {
        let muted_fg = cx.theme().muted_foreground;
        let del_flag = delete_files.clone();
        let del_ok = delete_files.clone();
        let shell_ok = shell.clone();

        dialog
            .title("Remove Download")
            .w(px(420.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .child(format!("Remove \"{name}\" from the download queue?")),
                    )
                    .child(
                        Checkbox::new("remove-delete-files")
                            .label("Also delete partial (.ndpart) and downloaded files from disk")
                            .checked(del_flag.get())
                            .on_click(move |checked, _, _| {
                                del_flag.set(*checked);
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("Removing a running download cancels it first."),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new()
                            .child(Button::new("remove-cancel").ghost().label("Cancel")),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("remove-confirm").danger().label("Remove")),
                    ),
            )
            .on_ok(move |_, _, cx| {
                shell_ok.update(cx, |s, cx| s.remove_download(id, del_ok.get(), cx));
                true
            })
    });
}

/// Opens the Settings modal to configure defaults, network protocol, and tray behavior.
pub fn open_settings_dialog(
    shell: Entity<AppShell>,
    current: AppSettings,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let dir_input = cx.new(|cx| {
        InputState::new(window, cx).default_value(current.default_dir.to_string_lossy().to_string())
    });
    let max_active_input =
        cx.new(|cx| InputState::new(window, cx).default_value(current.max_active.to_string()));
    let threads_input = cx.new(|cx| {
        InputState::new(window, cx).default_value(current.threads_per_download.to_string())
    });
    let speed_kib_input = cx.new(|cx| {
        let v = if current.global_speed_limit_bps > 0 {
            (current.global_speed_limit_bps / 1024).to_string()
        } else {
            String::new()
        };
        InputState::new(window, cx)
            .default_value(v)
            .placeholder("0 or empty = unlimited")
    });

    let force_http1 = Rc::new(Cell::new(current.force_http1));
    let minimize_to_tray = Rc::new(Cell::new(current.minimize_to_tray));
    let clipboard_monitor = Rc::new(Cell::new(current.clipboard_monitor));
    let chromium_id_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Chromium extension ID (optional; Firefox needs none)")
    });
    let browser_status: Rc<RefCell<Option<(String, bool)>>> = Rc::new(RefCell::new(None));
    let error_msg: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let fg = theme.foreground;
        let border = theme.border;
        let danger = theme.danger;

        let dir_ok = dir_input.clone();
        let active_ok = max_active_input.clone();
        let threads_ok = threads_input.clone();
        let speed_ok = speed_kib_input.clone();
        let h1_cb = force_http1.clone();
        let h1_ok = force_http1.clone();
        let tray_cb = minimize_to_tray.clone();
        let tray_ok = minimize_to_tray.clone();
        let clip_cb = clipboard_monitor.clone();
        let clip_ok = clipboard_monitor.clone();
        let chromium_btn_in = chromium_id_input.clone();
        let browser_status_btn = browser_status.clone();
        let current_browser_status = browser_status.borrow().clone();
        let err_ok = error_msg.clone();
        let shell_ok = shell.clone();
        let current_err = error_msg.borrow().clone();

        dialog
            .title("Settings")
            .w(px(500.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("Default download folder"),
                            )
                            .child(Input::new(&dir_input).id("settings-dir-input")),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child("Max active downloads (1–32)"),
                                    )
                                    .child(Input::new(&max_active_input).id("settings-max-active")),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child("Workers per download (1–32)"),
                                    )
                                    .child(Input::new(&threads_input).id("settings-threads")),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("Global speed limit (KiB/s)"),
                            )
                            .child(Input::new(&speed_kib_input).id("settings-speed-kib")),
                    )
                    .child(
                        Checkbox::new("settings-force-http1")
                            .label("Force HTTP/1.1 (separate TCP connections per worker)")
                            .checked(h1_cb.get())
                            .on_click(move |checked, _, _| {
                                h1_cb.set(*checked);
                            }),
                    )
                    .child(
                        Checkbox::new("settings-minimize-tray")
                            .label("Minimize to system tray when closing the window")
                            .checked(tray_cb.get())
                            .on_click(move |checked, _, _| {
                                tray_cb.set(*checked);
                            }),
                    )
                    .child(
                        Checkbox::new("settings-clipboard-monitor")
                            .label("Watch clipboard and send copied URLs to LinkGrabber")
                            .checked(clip_cb.get())
                            .on_click(move |checked, _, _| {
                                clip_cb.set(*checked);
                            }),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .pt_2()
                            .border_t_1()
                            .border_color(border)
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("Browser Integration (Native Messaging host)"),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(
                                                Input::new(&chromium_id_input)
                                                    .id("settings-chromium-id")
                                                    .small(),
                                            ),
                                    )
                                    .child(
                                        Button::new("settings-install-browser")
                                            .ghost()
                                            .small()
                                            .label("Install Host")
                                            .on_click(move |_, _, cx| {
                                                let raw_id =
                                                    chromium_btn_in.read(cx).value().to_string();
                                                let id_opt = (!raw_id.trim().is_empty())
                                                    .then_some(raw_id.as_str());
                                                let msg = match sibling_host_binary() {
                                                    Ok(bin) if !bin.is_file() => (
                                                        format!(
                                                            "Host binary not found at {}",
                                                            bin.display()
                                                        ),
                                                        true,
                                                    ),
                                                    Ok(bin) => match install_manifests(&bin, id_opt)
                                                    {
                                                        Ok(report)
                                                            if report
                                                                .skipped_chromium_missing_id =>
                                                        {
                                                            (
                                                                format!(
                                                                    "Installed Firefox manifest ({}). Enter a Chromium extension ID to also register Chrome/Brave/Edge.",
                                                                    report.installed.len()
                                                                ),
                                                                false,
                                                            )
                                                        }
                                                        Ok(report) => (
                                                            format!(
                                                                "Installed {} browser manifest(s) for Firefox & Chromium.",
                                                                report.installed.len()
                                                            ),
                                                            false,
                                                        ),
                                                        Err(err) => {
                                                            (format!("Install failed: {err}"), true)
                                                        }
                                                    },
                                                    Err(err) => {
                                                        (format!("Install failed: {err}"), true)
                                                    }
                                                };
                                                *browser_status_btn.borrow_mut() = Some(msg);
                                            }),
                                    ),
                            )
                            .children(current_browser_status.map(|(text, is_err)| {
                                div()
                                    .text_xs()
                                    .text_color(if is_err { danger } else { fg })
                                    .child(text)
                            })),
                    )
                    .child(
                        div().text_xs().text_color(muted_fg).child(
                            "Changes to concurrency and HTTP/1.1 take effect on next restart.",
                        ),
                    )
                    .children(
                        current_err
                            .map(|e| div().text_xs().text_color(danger).child(format!("! {e}"))),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new()
                            .child(Button::new("settings-cancel").ghost().label("Cancel")),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("settings-save").primary().label("Save")),
                    ),
            )
            .on_ok(move |_, _, cx| {
                let dir_val = dir_ok.read(cx).value().trim().to_string();
                let default_dir = match resolve_folder_input(&dir_val) {
                    Ok(p) => p,
                    Err(msg) => {
                        *err_ok.borrow_mut() = Some(msg);
                        return false;
                    }
                };
                let Ok(max_active) = active_ok.read(cx).value().trim().parse::<usize>() else {
                    *err_ok.borrow_mut() = Some("Max active downloads must be 1–32.".into());
                    return false;
                };
                if !(1..=32).contains(&max_active) {
                    *err_ok.borrow_mut() = Some("Max active downloads must be 1–32.".into());
                    return false;
                }
                let Ok(threads) = threads_ok.read(cx).value().trim().parse::<usize>() else {
                    *err_ok.borrow_mut() = Some("Workers per download must be 1–32.".into());
                    return false;
                };
                if !(1..=32).contains(&threads) {
                    *err_ok.borrow_mut() = Some("Workers per download must be 1–32.".into());
                    return false;
                }
                let raw_speed = speed_ok.read(cx).value().trim().to_string();
                let speed_bps = if raw_speed.is_empty() {
                    0
                } else {
                    match raw_speed.parse::<u64>() {
                        Ok(kib) => kib.saturating_mul(1024),
                        Err(_) => {
                            *err_ok.borrow_mut() =
                                Some("Speed limit must be a whole number in KiB/s.".into());
                            return false;
                        }
                    }
                };

                *err_ok.borrow_mut() = None;
                let updated = AppSettings {
                    default_dir,
                    max_active,
                    threads_per_download: threads,
                    global_speed_limit_bps: speed_bps,
                    force_http1: h1_ok.get(),
                    minimize_to_tray: tray_ok.get(),
                    clipboard_monitor: clip_ok.get(),
                };
                shell_ok.update(cx, |s, cx| s.save_settings(updated, cx));
                true
            })
    });
}

/// Opens a modal to paste raw text / URLs into LinkGrabber for batch probing.
pub fn open_paste_grab_dialog(
    shell: Entity<AppShell>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let text_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Paste URLs, markdown, or text containing http(s):// links")
    });
    let error_msg: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let initial_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            text_input.focus_handle(cx).focus(window, cx);
        }

        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let danger = theme.danger;
        let text_ok = text_input.clone();
        let err_ok = error_msg.clone();
        let shell_ok = shell.clone();
        let current_err = error_msg.borrow().clone();

        dialog
            .title("Grab Links")
            .w(px(520.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("Links are extracted, grouped into packages, and probed before downloading."),
                    )
                    .child(Input::new(&text_input).id("grab-paste-input"))
                    .children(
                        current_err
                            .map(|e| div().text_xs().text_color(danger).child(format!("! {e}"))),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new().child(Button::new("grab-paste-cancel").ghost().label("Cancel")),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("grab-paste-confirm").primary().label("Grab")),
                    ),
            )
            .on_ok(move |_, _, cx| {
                let raw = text_ok.read(cx).value().to_string();
                let urls = extract_urls(&raw);
                if urls.is_empty() {
                    *err_ok.borrow_mut() = Some("No valid http:// or https:// URLs found.".into());
                    return false;
                }
                *err_ok.borrow_mut() = None;
                shell_ok.update(cx, |s, cx| s.grab_urls(urls, true, cx));
                true
            })
    });
}

/// Opens a modal to rename a LinkGrabber package and change its save folder.
pub fn open_edit_package_dialog(
    shell: Entity<AppShell>,
    pkg_id: PackageId,
    current_name: String,
    current_dir: String,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let name_input = cx.new(|cx| InputState::new(window, cx).default_value(current_name));
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(current_dir));
    let error_msg: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let initial_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            name_input.focus_handle(cx).focus(window, cx);
        }
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let danger = theme.danger;
        let name_ok = name_input.clone();
        let dir_ok = dir_input.clone();
        let err_ok = error_msg.clone();
        let current_err = error_msg.borrow().clone();
        let shell_ok = shell.clone();

        dialog
            .title("Edit Package")
            .w(px(460.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted_fg).child("Package name"))
                            .child(Input::new(&name_input).id("edit-pkg-name")),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted_fg).child("Save to folder"))
                            .child(Input::new(&dir_input).id("edit-pkg-dir")),
                    )
                    .children(
                        current_err
                            .map(|e| div().text_xs().text_color(danger).child(format!("! {e}"))),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        DialogClose::new()
                            .child(Button::new("edit-pkg-cancel").ghost().label("Cancel")),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("edit-pkg-save").primary().label("Save")),
                    ),
            )
            .on_ok(move |_, _, cx| {
                let name = name_ok.read(cx).value().trim().to_string();
                let dir_raw = dir_ok.read(cx).value().trim().to_string();
                let dir = match resolve_folder_input(&dir_raw) {
                    Ok(p) => p,
                    Err(msg) => {
                        *err_ok.borrow_mut() = Some(msg);
                        return false;
                    }
                };
                *err_ok.borrow_mut() = None;
                shell_ok.update(cx, |s, cx| {
                    s.update_grab_package(pkg_id, name, dir, cx);
                });
                true
            })
    });
}

#[cfg(test)]
mod tests {
    use super::{build_requests_from_dialog, parse_urls, resolve_folder_input};
    use ndownloader_core::store::home_dir;
    use ndownloader_ipc::BrowserCapture;
    use std::path::PathBuf;

    #[test]
    fn parse_urls_accepts_batch_and_rejects_bad_schemes() {
        let batch = parse_urls("https://a.example/1.iso\n  http://b.example/2.zip  ").unwrap();
        assert_eq!(
            batch,
            vec!["https://a.example/1.iso", "http://b.example/2.zip"]
        );
        assert!(parse_urls("   ").is_err());
        assert!(parse_urls("ftp://nope.example/file").is_err());
    }

    #[test]
    fn resolve_folder_input_expands_tilde_and_rejects_relative_paths() {
        if let Some(home) = home_dir() {
            assert_eq!(resolve_folder_input("~").unwrap(), home);
            assert_eq!(
                resolve_folder_input("~/Videos").unwrap(),
                home.join("Videos")
            );
        }
        let abs = std::env::temp_dir().join("downloads");
        assert_eq!(resolve_folder_input(&abs.to_string_lossy()).unwrap(), abs);
        assert!(resolve_folder_input("relative/dir").is_err());
        assert!(resolve_folder_input("~other/Videos").is_err());
        assert!(resolve_folder_input("   ").is_err());
    }

    #[test]
    fn browser_capture_cookies_follow_origin_when_url_is_edited() {
        let cap = BrowserCapture {
            url: "https://files.example:443/downloads/a.zip".into(),
            suggested_filename: Some("a.zip".into()),
            referer: Some("https://files.example/".into()),
            user_agent: Some("TestBrowser/1".into()),
            cookies: Some("session=secret".into()),
            mime_type: None,
            browser: Some("firefox".into()),
        };

        // Path change on the same origin keeps cookies.
        let same = build_requests_from_dialog(
            vec!["https://files.example/other/b.zip".into()],
            None,
            Some(&cap),
        );
        assert_eq!(same[0].cookies.as_deref(), Some("session=secret"));

        // Scheme, host, or port changes drop cookies.
        for different in [
            "http://files.example/downloads/a.zip",
            "https://evil.example/downloads/a.zip",
            "https://files.example:8443/downloads/a.zip",
        ] {
            let specs = build_requests_from_dialog(vec![different.into()], None, Some(&cap));
            assert_eq!(
                specs[0].cookies, None,
                "cookies leaked to edited URL {different}"
            );
        }
    }
}
