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
use ndownloader_core::DownloadSnapshot;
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

/// Opens the IDM-style Add URL modal dialog.
pub fn open_add_url_dialog(
    shell: Entity<AppShell>,
    default_dir: String,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let url_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("https://example.com/file.iso (space-separated for batch)")
    });
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(default_dir));
    let filename_input =
        cx.new(|cx| InputState::new(window, cx).placeholder("Auto-detect from server"));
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
        let current_err = err_view.borrow().clone();

        dialog
            .title("Add Download")
            .w(px(520.))
            .child(
                v_flex()
                    .gap_3()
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
            .on_ok(move |_, _, cx| {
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
                    PathBuf::from(dir_str.trim())
                };
                let suggested = file_in.read(cx).value().trim().to_string();
                let suggested_opt = (!suggested.is_empty()).then_some(suggested);

                *err_ok.borrow_mut() = None;
                shell_ok.update(cx, |s, cx| {
                    s.enqueue_urls(urls, dir, suggested_opt, paused_ok.get(), cx);
                });
                true
            })
    });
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

#[cfg(test)]
mod tests {
    use super::parse_urls;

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
}
