//! Dialogs: add downloads, speed limit, remove, folders, browsers, and LinkGrabber packages.

use crate::app::AppShell;
use crate::browsers::{Browser, Step};
use crate::format::{display_name, name_from_url, short_dir};
use crate::ui::{Palette, category_icon, icon, icon_tile, segment, segments};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    clipboard::Clipboard,
    dialog::{Dialog, DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Div, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px,
};
use ndownloader_core::grabber::extract_urls;
use ndownloader_core::probe::same_origin;
use ndownloader_core::store::home_dir;
use ndownloader_core::{
    Category, DownloadId, DownloadSnapshot, DownloadState, PackageId, RequestSpec,
};
use ndownloader_ipc::BrowserCapture;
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
        return Err("Enter at least one http or https link.".to_string());
    }

    for url in &tokens {
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return Err(format!("Only http and https links work: {url}"));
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

pub(crate) type ErrorSlot = Rc<RefCell<Option<String>>>;
/// Adds the downloads, paused or not, and says whether the dialog can close.
type Submit = Rc<dyn Fn(bool, &mut Window, &mut App) -> bool>;

/// Size and spacing shared by every dialog.
pub(crate) fn framed(dialog: Dialog, width: f32, p: &Palette) -> Dialog {
    dialog
        .w(px(width))
        .p(px(24.))
        .bg(p.card)
        .text_size(px(14.))
        .line_height(px(20.))
}

pub(crate) fn heading(name: IconName, title: String, note: String, p: &Palette) -> Div {
    h_flex()
        .gap(px(14.))
        .pr(px(24.))
        .pb(px(12.))
        .child(icon_tile(name, p))
        .child(
            v_flex()
                .min_w_0()
                .child(
                    div()
                        .text_size(px(16.))
                        .line_height(px(22.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(title),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(p.fg2)
                        .child(note),
                ),
        )
}

pub(crate) fn field(label: &'static str, control: impl IntoElement, p: &Palette) -> Div {
    v_flex()
        .gap(px(6.))
        .child(div().text_size(px(13.)).text_color(p.fg2).child(label))
        .child(control)
}

/// Folder path that can be typed or picked with Browse.
pub(crate) fn folder_field(
    id: &'static str,
    label: &'static str,
    input: &Entity<InputState>,
    error: &ErrorSlot,
    p: &Palette,
) -> Div {
    let (pick_into, error) = (input.clone(), error.clone());
    let browse = Button::new(SharedString::from(format!("{id}-browse")))
        .small()
        .label("Browse")
        .on_click(move |_, window, cx| {
            browse_folder(pick_into.clone(), error.clone(), window, cx);
        });
    let control = Input::new(input)
        .id(id)
        .min_h(px(38.))
        .prefix(icon(IconName::FolderOpen, p.fg3))
        .suffix(browse);
    field(label, control, p)
}

fn browse_folder(input: Entity<InputState>, error: ErrorSlot, window: &mut Window, cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: None,
    });
    window
        .spawn(cx, async move |cx| {
            let picked = picked.await;
            let _ = cx.update(|window, cx| {
                match picked {
                    Ok(Ok(Some(paths))) => {
                        if let Some(dir) = paths.first() {
                            let dir = short_dir(dir);
                            input.update(cx, |input, cx| input.set_value(dir, window, cx));
                        }
                    }
                    Ok(Err(_)) => {
                        *error.borrow_mut() = Some(
                            "This desktop has no folder picker. Type the folder instead.".into(),
                        );
                    }
                    // Closed without picking a folder.
                    Ok(Ok(None)) | Err(_) => {}
                }
                window.refresh();
            });
        })
        .detach();
}

pub(crate) fn error_line(error: &ErrorSlot, p: &Palette) -> Option<Div> {
    let text = error.borrow().clone()?;
    Some(
        div()
            .flex()
            .gap(px(8.))
            .text_size(px(13.))
            .text_color(p.bad)
            .child(icon(IconName::TriangleAlert, p.bad).mt(px(2.)))
            .child(div().flex_1().min_w_0().child(text)),
    )
}

/// Cancel and one main button, which runs the dialog's `on_ok`.
pub(crate) fn footer(cancel_id: &'static str, confirm: Button) -> DialogFooter {
    footer_with_dismiss(Button::new(cancel_id).label("Cancel"), confirm)
}

pub(crate) fn footer_with_dismiss(dismiss: Button, confirm: Button) -> DialogFooter {
    DialogFooter::new()
        .child(
            // The kit stretches both to equal halves unless something holds them.
            div()
                .flex_none()
                .child(DialogClose::new().child(dismiss.outline().h(px(36.)))),
        )
        .child(
            div()
                .flex_none()
                .child(DialogAction::new().child(confirm.h(px(36.)))),
        )
}

pub fn open_add_dialog(shell: Entity<AppShell>, links: String, window: &mut Window, cx: &mut App) {
    open_download_dialog(shell, links, None, window, cx);
}

/// Opens the Add dialog for a download the browser handed over, keeping its
/// file name, cookies, `Referer`, and `User-Agent`.
pub fn open_capture_dialog(
    shell: Entity<AppShell>,
    capture: BrowserCapture,
    window: &mut Window,
    cx: &mut App,
) {
    open_download_dialog(shell, capture.url.clone(), Some(capture), window, cx);
}

fn open_download_dialog(
    shell: Entity<AppShell>,
    links: String,
    capture: Option<BrowserCapture>,
    window: &mut Window,
    cx: &mut App,
) {
    let default_dir = short_dir(&shell.read(cx).settings().default_dir);
    let initial_name = capture
        .as_ref()
        .and_then(|c| c.suggested_filename.clone())
        .unwrap_or_default();

    let links_input = cx.new(|cx| {
        TextareaState::new(window, cx)
            .rows(3)
            .submit_on_enter(true)
            .default_value(links)
            .placeholder("https://")
    });
    let name_input = cx.new(|cx| InputState::new(window, cx).default_value(initial_name));
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(default_dir));
    let chosen_type: Rc<Cell<Option<Category>>> = Rc::default();
    let error = ErrorSlot::default();
    let initial_focus = Cell::new(true);
    let shown_guess = RefCell::new(String::new());

    let submit: Submit = {
        let (shell, capture, error) = (shell.clone(), capture.clone(), error.clone());
        let (links_input, name_input) = (links_input.clone(), name_input.clone());
        let (dir_input, chosen_type) = (dir_input.clone(), chosen_type.clone());
        Rc::new(move |start_paused, window, cx| {
            let form = parse_urls(&links_input.read(cx).value())
                .and_then(|urls| Ok((urls, resolve_folder_input(&dir_input.read(cx).value())?)));
            let (urls, dir) = match form {
                Ok(form) => form,
                Err(msg) => {
                    *error.borrow_mut() = Some(msg);
                    window.refresh();
                    return false;
                }
            };
            let name = name_input.read(cx).value().trim().to_string();
            let name = (!name.is_empty()).then_some(name);
            let specs = build_requests_from_dialog(urls, name, capture.as_ref());
            let outcome = shell.update(cx, |s, cx| {
                s.enqueue_requests(specs, dir, chosen_type.get(), start_paused, cx)
            });
            let Some(err) = outcome.error else {
                return true;
            };
            let remaining = outcome.remaining.join("\n");
            links_input.update(cx, |input, cx| input.set_value(remaining, window, cx));
            *error.borrow_mut() = Some(format!(
                "Added {}, {} not added: {err}",
                outcome.added,
                outcome.remaining.len()
            ));
            window.refresh();
            false
        })
    };

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            if capture.is_some() {
                name_input.focus_handle(cx).focus(window, cx);
            } else {
                links_input.focus_handle(cx).focus(window, cx);
            }
        }

        let p = Palette::of(cx);
        let links = links_input.read(cx).value();
        let mut urls = links.split_whitespace();
        let first = urls.next().unwrap_or_default();
        let single = urls.next().is_none();

        // The name field shows what the link itself suggests until you type.
        let guess = name_from_url(first).unwrap_or_else(|| "From the server".into());
        if *shown_guess.borrow() != guess {
            shown_guess.replace(guess.clone());
            name_input.update(cx, |input, cx| {
                input.set_placeholder(guess.clone(), window, cx);
            });
        }
        let typed = name_input.read(cx).value();
        let name = if typed.is_empty() { &guess } else { &*typed };
        let shown_type = chosen_type
            .get()
            .or_else(|| single.then(|| Category::from_filename(name)));

        let header = match &capture {
            Some(cap) => heading(
                category_icon(shown_type.unwrap_or_default()),
                format!("Download from {}", browser_name(cap)),
                cap.url.clone(),
                &p,
            ),
            None => heading(
                IconName::Plus,
                "Add download".into(),
                "File name and type are filled in from the link".into(),
                &p,
            ),
        };
        let types = segments(&p).w_full().children(Category::ALL.map(|cat| {
            let on = shown_type == Some(cat);
            let chosen_type = chosen_type.clone();
            segment(format!("add-type-{}", cat.as_db_str()), on, &p)
                .flex_1()
                .flex_col()
                .h(px(56.))
                .px(px(4.))
                .gap(px(4.))
                .on_click(move |_, window, _| {
                    chosen_type.set(Some(cat));
                    window.refresh();
                })
                .child(icon(category_icon(cat), if on { p.fg } else { p.fg3 }))
                .child(cat.label())
        }));
        let (submit_paused, submit_ok) = (submit.clone(), submit.clone());

        framed(dialog, 540., &p)
            .title(header)
            .child(
                v_flex()
                    .gap(px(16.))
                    .when(capture.is_none(), |s| {
                        s.child(field(
                            "Links, one per line",
                            Textarea::new(&links_input).h(px(84.)),
                            &p,
                        ))
                    })
                    .when(single, |s| {
                        s.child(field(
                            "File name",
                            Input::new(&name_input)
                                .id("add-filename-input")
                                .min_h(px(38.)),
                            &p,
                        ))
                    })
                    .child(folder_field(
                        "add-dir-input",
                        "Save in",
                        &dir_input,
                        &error,
                        &p,
                    ))
                    .child(field("File type", types, &p))
                    .children(error_line(&error, &p)),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        div().flex_none().child(
                            Button::new("add-paused")
                                .outline()
                                .h(px(36.))
                                .label("Add paused")
                                .on_click(move |_, window, cx| {
                                    if submit_paused(true, window, cx) {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                    )
                    .child(
                        div().flex_none().child(
                            DialogAction::new().child(
                                Button::new("add-confirm")
                                    .primary()
                                    .h(px(36.))
                                    .icon(icon(IconName::Download, p.bg))
                                    .label("Download"),
                            ),
                        ),
                    ),
            )
            .on_ok(move |_, window, cx| submit_ok(false, window, cx))
    });
}

fn browser_name(cap: &BrowserCapture) -> String {
    let name = cap.browser.as_deref().unwrap_or_default().trim();
    let mut letters = name.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => "your browser".to_string(),
    }
}

pub(crate) const SPEED_PRESETS: [(&str, &str, u64); 5] = [
    ("speed-unlimited", "None", 0),
    ("speed-512k", "512 KiB/s", 512 * 1024),
    ("speed-1m", "1 MiB/s", 1024 * 1024),
    ("speed-5m", "5 MiB/s", 5 * 1024 * 1024),
    ("speed-10m", "10 MiB/s", 10 * 1024 * 1024),
];

/// Sets the speed limit of one download, or the shared one for `target: None`.
pub fn open_speed_limit_dialog(
    shell: Entity<AppShell>,
    target: Option<DownloadId>,
    window: &mut Window,
    cx: &mut App,
) {
    let kib_text = |bps: u64| match bps / 1024 {
        0 => String::new(),
        kib => kib.to_string(),
    };
    let current = kib_text(shell.read(cx).speed_limit_bps(target));
    let kib_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(current)
            .placeholder("No limit")
    });
    let error = ErrorSlot::default();
    let note = match target.and_then(|id| shell.read(cx).row(id)) {
        Some(row) => display_name(row),
        None => "Shared by all HTTP downloads".to_string(),
    };

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let typed = kib_input.read(cx).value().trim().to_string();
        let presets = segments(&p)
            .w_full()
            .children(SPEED_PRESETS.map(|(id, label, bps)| {
                let kib_input = kib_input.clone();
                segment(id, typed == kib_text(bps), &p)
                    .flex_1()
                    .px(px(4.))
                    .on_click(move |_, window, cx| {
                        let text = kib_text(bps);
                        kib_input.update(cx, |input, cx| input.set_value(text, window, cx));
                    })
                    .child(label)
            }));
        let (kib_ok, error_ok, shell_ok) = (kib_input.clone(), error.clone(), shell.clone());

        framed(dialog, 460., &p)
            .title(heading(
                IconName::Gauge,
                "Speed limit".into(),
                note.clone(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(presets)
                    .child(field(
                        "Other, in KiB/s",
                        Input::new(&kib_input).id("speed-kib-input").min_h(px(38.)),
                        &p,
                    ))
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "speed-close",
                Button::new("speed-apply").primary().label("Set limit"),
            ))
            .on_ok(move |_, _, cx| {
                let typed = kib_ok.read(cx).value().trim().to_string();
                let kib = if typed.is_empty() {
                    Ok(0)
                } else {
                    typed.parse::<u64>()
                };
                let Ok(kib) = kib else {
                    *error_ok.borrow_mut() =
                        Some("Enter a whole number, or leave it empty for no limit.".into());
                    return false;
                };
                shell_ok.update(cx, |s, cx| {
                    s.set_speed_limit(target, kib.saturating_mul(1024), cx);
                });
                true
            })
    });
}

/// Asks before cancelling, since that throws away what has arrived so far.
pub fn open_cancel_dialog(
    shell: Entity<AppShell>,
    row: DownloadSnapshot,
    window: &mut Window,
    cx: &mut App,
) {
    let name = display_name(&row);
    let id = row.id;

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let shell_ok = shell.clone();

        framed(dialog, 460., &p)
            .title(heading(
                IconName::X,
                "Cancel download".into(),
                name.clone(),
                &p,
            ))
            .child(
                div()
                    .text_color(p.fg2)
                    .child("This deletes the unfinished file. Pause it to carry on later."),
            )
            .footer(footer_with_dismiss(
                Button::new("cancel-dismiss").label("Keep it"),
                Button::new("cancel-confirm")
                    .danger()
                    .label("Cancel download"),
            ))
            .on_ok(move |_, _, cx| {
                shell_ok.update(cx, |s, cx| s.cancel(id, cx));
                true
            })
    });
}

/// Asks before removing a download, with the choice to delete a finished file too.
pub fn open_remove_dialog(
    shell: Entity<AppShell>,
    row: DownloadSnapshot,
    window: &mut Window,
    cx: &mut App,
) {
    let delete_files = Rc::new(Cell::new(false));
    let name = display_name(&row);
    let id = row.id;
    let done = row.state == DownloadState::Done;
    let note = if done {
        "It leaves the list. The file stays where it is."
    } else {
        "It leaves the list, and its unfinished file is deleted."
    };

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let (del_flag, del_ok) = (delete_files.clone(), delete_files.clone());
        let shell_ok = shell.clone();

        framed(dialog, 460., &p)
            .title(heading(
                IconName::Trash,
                "Remove download".into(),
                name.clone(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(div().text_color(p.fg2).child(note))
                    .children(done.then(|| {
                        Checkbox::new("remove-delete-files")
                            .label("Also delete the file from disk")
                            .checked(del_flag.get())
                            .on_click(move |checked, window, _| {
                                del_flag.set(*checked);
                                window.refresh();
                            })
                    })),
            )
            .footer(footer(
                "remove-cancel",
                Button::new("remove-confirm").danger().label("Remove"),
            ))
            .on_ok(move |_, _, cx| {
                shell_ok.update(cx, |s, cx| s.remove_download(id, del_ok.get(), cx));
                true
            })
    });
}

/// Changes the folder new downloads are saved in.
pub fn open_folder_dialog(shell: Entity<AppShell>, window: &mut Window, cx: &mut App) {
    let current = short_dir(&shell.read(cx).settings().default_dir);
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(current));
    let error = ErrorSlot::default();

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let (dir_ok, error_ok, shell_ok) = (dir_input.clone(), error.clone(), shell.clone());

        framed(dialog, 460., &p)
            .title(heading(
                IconName::FolderOpen,
                "Download folder".into(),
                "New downloads are saved here".into(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(folder_field(
                        "settings-dir-input",
                        "Folder",
                        &dir_input,
                        &error,
                        &p,
                    ))
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "folder-cancel",
                Button::new("folder-save").primary().label("Save"),
            ))
            .on_ok(
                move |_, _, cx| match resolve_folder_input(&dir_ok.read(cx).value()) {
                    Ok(dir) => {
                        shell_ok.update(cx, |s, cx| s.update_settings(|s| s.default_dir = dir, cx));
                        true
                    }
                    Err(msg) => {
                        *error_ok.borrow_mut() = Some(msg);
                        false
                    }
                },
            )
    });
}

/// Tick for a browser whose extension has reached the app.
pub fn connected_mark(p: &Palette) -> Div {
    h_flex()
        .gap(px(8.))
        .text_size(px(13.))
        .text_color(p.fg2)
        .child(icon(IconName::Check, p.fg2).size(px(14.)))
        .child("Connected")
}

/// Shows what is left to do in the browser and when its extension connects.
pub fn open_browser_dialog(
    shell: Entity<AppShell>,
    browser: Browser,
    steps: Vec<Step>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = match browser {
        Browser::Firefox => "Set up Firefox",
        Browser::Chromium => "Set up Chrome, Brave or Edge",
    };
    let initial_pings = shell.read(cx).browser_ping_count(browser);

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let (status_text, status) = if shell.read(cx).browser_ping_count(browser) > initial_pings {
            ("Connected", connected_mark(&p))
        } else {
            let text = "Waiting for the extension";
            (text, div().text_size(px(13.)).text_color(p.fg2).child(text))
        };

        framed(dialog, 500., &p)
            .title(heading(
                IconName::Puzzle,
                title.into(),
                "Finish this in the browser".into(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(16.))
                    .children(steps.iter().enumerate().map(|(i, s)| step_row(i, s, &p))),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        h_flex()
                            .id("browser-dialog-status")
                            .aria_label(status_text)
                            .test_support()
                            .flex_1()
                            .child(status),
                    )
                    .child(
                        div().flex_none().child(
                            DialogClose::new().child(
                                Button::new("browser-close")
                                    .outline()
                                    .h(px(36.))
                                    .label("Close"),
                            ),
                        ),
                    ),
            )
    });
}

fn step_row(index: usize, step: &Step, p: &Palette) -> Div {
    let copy = step.copy.clone().map(|text| {
        h_flex()
            .pl(px(12.))
            .pr(px(6.))
            .py(px(6.))
            .gap(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.line)
            .bg(p.bg)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(13.))
                    .child(text.clone()),
            )
            .child(Clipboard::new(("browser-step", index)).value(text))
    });
    div()
        .flex()
        .gap(px(12.))
        .child(
            div()
                .w(px(16.))
                .flex_shrink_0()
                .text_color(p.fg3)
                .child(format!("{}.", index + 1)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(8.))
                .child(step.text)
                .children(copy),
        )
}

/// Takes any text and collects the links in it into LinkGrabber.
pub fn open_paste_grab_dialog(shell: Entity<AppShell>, window: &mut Window, cx: &mut App) {
    let text_input = cx.new(|cx| {
        TextareaState::new(window, cx)
            .rows(6)
            .submit_on_enter(true)
            .placeholder("https://")
    });
    let error = ErrorSlot::default();
    let initial_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            text_input.focus_handle(cx).focus(window, cx);
        }
        let p = Palette::of(cx);
        let (text_ok, error_ok, shell_ok) = (text_input.clone(), error.clone(), shell.clone());

        framed(dialog, 540., &p)
            .title(heading(
                IconName::Clipboard,
                "Paste links".into(),
                "Any text works, the links are picked out of it".into(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(Textarea::new(&text_input).h(px(140.)))
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "grab-paste-cancel",
                Button::new("grab-paste-confirm")
                    .primary()
                    .label("Add to LinkGrabber"),
            ))
            .on_ok(move |_, _, cx| {
                let urls = extract_urls(&text_ok.read(cx).value());
                if urls.is_empty() {
                    *error_ok.borrow_mut() = Some("There are no http or https links in it.".into());
                    return false;
                }
                shell_ok.update(cx, |s, cx| s.grab_urls(urls, true, cx));
                true
            })
    });
}

/// Renames a LinkGrabber package and changes the folder it saves to.
pub fn open_edit_package_dialog(
    shell: Entity<AppShell>,
    pkg_id: PackageId,
    current_name: String,
    current_dir: String,
    window: &mut Window,
    cx: &mut App,
) {
    let name_input = cx.new(|cx| InputState::new(window, cx).default_value(current_name));
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(current_dir));
    let error = ErrorSlot::default();
    let initial_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            name_input.focus_handle(cx).focus(window, cx);
        }
        let p = Palette::of(cx);
        let (name_ok, dir_ok) = (name_input.clone(), dir_input.clone());
        let (error_ok, shell_ok) = (error.clone(), shell.clone());

        framed(dialog, 460., &p)
            .title(heading(
                IconName::FolderOpen,
                "Edit package".into(),
                "All its links are saved in this folder".into(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(field(
                        "Name",
                        Input::new(&name_input).id("edit-pkg-name").min_h(px(38.)),
                        &p,
                    ))
                    .child(folder_field(
                        "edit-pkg-dir",
                        "Save in",
                        &dir_input,
                        &error,
                        &p,
                    ))
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "edit-pkg-cancel",
                Button::new("edit-pkg-save").primary().label("Save"),
            ))
            .on_ok(move |_, _, cx| {
                let name = name_ok.read(cx).value().trim().to_string();
                match resolve_folder_input(&dir_ok.read(cx).value()) {
                    Ok(dir) => {
                        shell_ok.update(cx, |s, cx| s.update_grab_package(pkg_id, name, dir, cx));
                        true
                    }
                    Err(msg) => {
                        *error_ok.borrow_mut() = Some(msg);
                        false
                    }
                }
            })
    });
}

#[cfg(test)]
mod tests {
    use super::{build_requests_from_dialog, parse_urls, resolve_folder_input};
    use ndownloader_core::store::home_dir;
    use ndownloader_ipc::BrowserCapture;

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
