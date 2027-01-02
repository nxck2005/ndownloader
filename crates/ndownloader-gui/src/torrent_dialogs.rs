//! Torrent modals: Add Torrent (.torrent + magnet preview + "Add now"),
//! Remove Torrent, Torrent Speed Limit, Change Save Folder / Move, Seeding Limits,
//! and Settings helpers (default folder + listening port).

use crate::app::AppShell;
use crate::dialogs::{
    ErrorSlot, SPEED_PRESETS, error_line, field, folder_field, footer, framed, heading,
    resolve_folder_input,
};
use crate::format::{human_bytes, short_dir};
use crate::torrent_backend::TorrentBackend;
use crate::ui::{Palette, icon, segment, segments};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, BackgroundExecutor, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, ParentElement as _, PathPromptOptions, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px,
};
use ndownloader_torrent::file_priority;
use ndownloader_torrent::manager::{
    AddMagnetNowRequest, AddTorrentRequest, MagnetPreviewState, PreviewId, TorrentPreview,
    TorrentSnapshot, TorrentState,
};
use ndownloader_torrent::paths::existing_files_at;
use ndownloader_torrent::store::TorrentId;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const MAGNET_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DIR_RECHECK_DEBOUNCE: Duration = Duration::from_millis(250);

/// Finds the first `magnet:?...` token inside pasted text.
pub fn extract_magnet_uri(raw: &str) -> Option<String> {
    raw.split_whitespace()
        .map(str::trim)
        .find(|t| {
            t.len() > 8
                && t.get(..8)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:?"))
        })
        .map(str::to_string)
}

/// Fallback magnet URI constructed from a torrent's saved infohash(es).
pub fn magnet_link_for_row(row: &TorrentSnapshot) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(v1) = &row.infohash_v1 {
        parts.push(format!("xt=urn:btih:{v1}"));
    }
    if let Some(v2) = &row.infohash_v2 {
        parts.push(format!("xt=urn:btmh:1220{v2}"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("magnet:?{}", parts.join("&")))
}

/// Ensures any active in-dialog magnet preview is cancelled off the UI thread
/// even when the user closes the modal via Cancel, Escape, X, or outside click.
struct PreviewGuard {
    backend: Arc<dyn TorrentBackend>,
    id: Option<PreviewId>,
    executor: BackgroundExecutor,
}

impl PreviewGuard {
    fn new(backend: Arc<dyn TorrentBackend>, id: PreviewId, executor: BackgroundExecutor) -> Self {
        Self {
            backend,
            id: Some(id),
            executor,
        }
    }

    fn take_id(&mut self) -> Option<PreviewId> {
        self.id.take()
    }

    fn cancel_now(&mut self) {
        if let Some(pid) = self.id.take() {
            let backend = Arc::clone(&self.backend);
            self.executor
                .spawn(async move {
                    backend.cancel_magnet_preview(pid);
                })
                .detach();
        }
    }

    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for PreviewGuard {
    fn drop(&mut self) {
        self.cancel_now();
    }
}

type InspectBytesFn = Rc<dyn Fn(Vec<u8>, &mut Window, &mut App)>;
type LoadMagnetFn = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Default)]
struct AddTorrentDialogState {
    preview: Option<TorrentPreview>,
    selected_files: Vec<bool>,
    /// Magnet URI that actually produced `preview`, independent of later edits in `magnet_input`.
    source_magnet_uri: Option<String>,
    /// Magnet URI currently being fetched, so typing a different link re-enables Load.
    active_magnet_uri: Option<String>,
    /// Raw folder input value last checked with `existing_files_at`.
    last_checked_dir: String,
    /// Sequence counter for debounced folder re-checks.
    dir_check_epoch: u64,
    loading_magnet: bool,
    loading_file: bool,
    submitting: bool,
    active_preview: Option<PreviewGuard>,
    /// Sequence counter so superseded async loads ignore late completions.
    epoch: u64,
}

pub fn open_add_torrent_dialog(
    shell: Entity<AppShell>,
    initial_magnet: String,
    window: &mut Window,
    cx: &mut App,
) {
    open_add_torrent_inner(shell, initial_magnet, None, window, cx);
}

/// Opens the Add Torrent dialog pre-loaded with raw `.torrent` bytes (used by
/// headless UI tests).
#[cfg(test)]
pub fn open_add_torrent_dialog_with_bytes(
    shell: Entity<AppShell>,
    torrent_bytes: Vec<u8>,
    window: &mut Window,
    cx: &mut App,
) {
    open_add_torrent_inner(shell, String::new(), Some(torrent_bytes), window, cx);
}

fn open_add_torrent_inner(
    shell: Entity<AppShell>,
    initial_magnet: String,
    initial_bytes: Option<Vec<u8>>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(backend) = shell.read(cx).torrent_backend() else {
        shell.update(cx, |s, cx| {
            s.set_status("Torrents are unavailable right now.", true, cx);
        });
        return;
    };

    let default_dir_path = shell.read(cx).torrent_settings().default_dir;
    let default_dir = short_dir(&default_dir_path);
    let magnet_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(initial_magnet.clone())
            .placeholder("magnet:?xt=urn:btih:...")
    });
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(default_dir));
    let start_paused = Rc::new(Cell::new(false));
    let error = ErrorSlot::default();
    let state = Rc::new(RefCell::new(AddTorrentDialogState::default()));
    let initial_focus = Cell::new(true);

    // Helper: inspect `.torrent` bytes off the UI thread. Holds only a `Weak` ref to
    // `state` so closing the dialog drops `AddTorrentDialogState` and `PreviewGuard` at once.
    let start_inspect_bytes: InspectBytesFn = {
        let (backend, dir_input, error, state_weak, fallback_dir) = (
            Arc::clone(&backend),
            dir_input.clone(),
            error.clone(),
            Rc::downgrade(&state),
            default_dir_path.clone(),
        );
        Rc::new(move |bytes: Vec<u8>, window: &mut Window, cx: &mut App| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let raw_dir = dir_input.read(cx).value().to_string();
            let resolved_dir = resolve_folder_input(&raw_dir).ok();
            let dir_valid = resolved_dir.is_some();
            let save_dir = resolved_dir.unwrap_or_else(|| fallback_dir.clone());
            let (epoch, old_preview_id) = {
                let mut st = state.borrow_mut();
                let old_pid = st.active_preview.take().and_then(|mut g| g.take_id());
                st.epoch += 1;
                st.loading_file = true;
                st.loading_magnet = false;
                st.source_magnet_uri = None;
                st.active_magnet_uri = None;
                st.preview = None;
                st.selected_files.clear();
                (st.epoch, old_pid)
            };
            *error.borrow_mut() = None;
            window.refresh();

            let backend_bg = Arc::clone(&backend);
            let state_done = state_weak.clone();
            let error_done = error.clone();
            window
                .spawn(cx, async move |cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            if let Some(old_pid) = old_preview_id {
                                backend_bg.cancel_magnet_preview(old_pid);
                            }
                            backend_bg.inspect_torrent_bytes(bytes, save_dir)
                        })
                        .await;
                    let _ = cx.update(|window, _| {
                        let Some(state_done) = state_done.upgrade() else {
                            return;
                        };
                        let mut st = state_done.borrow_mut();
                        if st.epoch != epoch {
                            return;
                        }
                        st.loading_file = false;
                        match res {
                            Ok(mut preview) => {
                                if !dir_valid {
                                    preview.existing_files.fill(false);
                                }
                                st.last_checked_dir = raw_dir;
                                st.selected_files = vec![true; preview.files.len()];
                                if preview.is_duplicate {
                                    *error_done.borrow_mut() =
                                        Some("This torrent is already in your list.".into());
                                }
                                st.preview = Some(preview);
                            }
                            Err(err) => {
                                *error_done.borrow_mut() = Some(err.to_string());
                            }
                        }
                        window.refresh();
                    });
                })
                .detach();
        })
    };

    // Helper: start magnet metadata preview off-UI and poll until ready.
    let start_magnet_load: LoadMagnetFn = {
        let (backend, magnet_input, dir_input, error, state_weak, fallback_dir) = (
            Arc::clone(&backend),
            magnet_input.clone(),
            dir_input.clone(),
            error.clone(),
            Rc::downgrade(&state),
            default_dir_path.clone(),
        );
        Rc::new(move |window: &mut Window, cx: &mut App| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let uri = magnet_input.read(cx).value().trim().to_string();
            if uri.is_empty()
                || !uri
                    .get(..8)
                    .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
            {
                *error.borrow_mut() =
                    Some("Enter a magnet:? link or choose a .torrent file.".into());
                window.refresh();
                return;
            }
            let (epoch, old_preview_id) = {
                let mut st = state.borrow_mut();
                let old_pid = st.active_preview.take().and_then(|mut g| g.take_id());
                st.epoch += 1;
                st.loading_magnet = true;
                st.loading_file = false;
                st.source_magnet_uri = Some(uri.clone());
                st.active_magnet_uri = Some(uri.clone());
                st.preview = None;
                st.selected_files.clear();
                (st.epoch, old_pid)
            };
            *error.borrow_mut() = None;
            window.refresh();

            let backend_start = Arc::clone(&backend);
            let backend_poll = Arc::clone(&backend);
            let dir_poll = dir_input.clone();
            let fallback_poll = fallback_dir.clone();
            let state_poll = state_weak.clone();
            let error_poll = error.clone();
            let executor = cx.background_executor().clone();

            window
                .spawn(cx, async move |cx| {
                    let started = cx
                        .background_executor()
                        .spawn(async move {
                            // Sequence cancel before start so re-loading the same hash
                            // never races with `duplicate_is_error`.
                            if let Some(old_pid) = old_preview_id {
                                backend_start.cancel_magnet_preview(old_pid);
                            }
                            backend_start.start_magnet_preview(uri)
                        })
                        .await;
                    let pid = match started {
                        Ok(pid) => {
                            let keep = cx
                                .update(|window, _| {
                                    let Some(state_poll) = state_poll.upgrade() else {
                                        return false;
                                    };
                                    let mut st = state_poll.borrow_mut();
                                    if st.epoch != epoch {
                                        return false;
                                    }
                                    st.active_preview = Some(PreviewGuard::new(
                                        Arc::clone(&backend_poll),
                                        pid,
                                        executor.clone(),
                                    ));
                                    window.refresh();
                                    true
                                })
                                .unwrap_or(false);
                            if !keep {
                                let b = Arc::clone(&backend_poll);
                                cx.background_executor()
                                    .spawn(async move { b.cancel_magnet_preview(pid) })
                                    .await;
                                return;
                            }
                            pid
                        }
                        Err(err) => {
                            let _ = cx.update(|window, _| {
                                if let Some(state_poll) = state_poll.upgrade() {
                                    let mut st = state_poll.borrow_mut();
                                    if st.epoch == epoch {
                                        st.loading_magnet = false;
                                        st.active_magnet_uri = None;
                                        *error_poll.borrow_mut() = Some(err.to_string());
                                        window.refresh();
                                    }
                                }
                            });
                            return;
                        }
                    };

                    loop {
                        let poll_dir = cx
                            .update(|_, cx| {
                                let state_poll = state_poll.upgrade()?;
                                let st = state_poll.borrow();
                                if st.epoch != epoch || !st.loading_magnet {
                                    return None;
                                }
                                let raw = dir_poll.read(cx).value().to_string();
                                let resolved = resolve_folder_input(&raw).ok();
                                let dir_valid = resolved.is_some();
                                Some((
                                    raw,
                                    resolved.unwrap_or_else(|| fallback_poll.clone()),
                                    dir_valid,
                                ))
                            })
                            .ok()
                            .flatten();
                        let Some((raw_dir, save_dir, dir_valid)) = poll_dir else {
                            return;
                        };

                        let b = Arc::clone(&backend_poll);
                        let poll_res = cx
                            .background_executor()
                            .spawn(async move { b.poll_magnet_preview(pid, save_dir) })
                            .await;

                        let done = cx
                            .update(|window, _| {
                                let Some(state_poll) = state_poll.upgrade() else {
                                    return true;
                                };
                                let mut st = state_poll.borrow_mut();
                                if st.epoch != epoch {
                                    return true;
                                }
                                match poll_res {
                                    Ok(MagnetPreviewState::Pending) => false,
                                    Ok(MagnetPreviewState::Ready(mut preview)) => {
                                        if let Some(mut g) = st.active_preview.take() {
                                            // Engine already cleaned up preview on Ready.
                                            g.disarm();
                                        }
                                        if !dir_valid {
                                            preview.existing_files.fill(false);
                                        }
                                        st.loading_magnet = false;
                                        st.active_magnet_uri = None;
                                        st.last_checked_dir = raw_dir;
                                        st.selected_files = vec![true; preview.files.len()];
                                        if preview.is_duplicate {
                                            *error_poll.borrow_mut() = Some(
                                                "This torrent is already in your list.".into(),
                                            );
                                        }
                                        st.preview = Some(*preview);
                                        window.refresh();
                                        true
                                    }
                                    Ok(MagnetPreviewState::Duplicate) => {
                                        if let Some(mut g) = st.active_preview.take() {
                                            g.disarm();
                                        }
                                        st.loading_magnet = false;
                                        st.active_magnet_uri = None;
                                        *error_poll.borrow_mut() =
                                            Some("This torrent is already in your list.".into());
                                        window.refresh();
                                        true
                                    }
                                    Ok(MagnetPreviewState::Failed(msg)) => {
                                        if let Some(mut g) = st.active_preview.take() {
                                            g.disarm();
                                        }
                                        st.loading_magnet = false;
                                        st.active_magnet_uri = None;
                                        *error_poll.borrow_mut() = Some(msg);
                                        window.refresh();
                                        true
                                    }
                                    Err(err) => {
                                        st.loading_magnet = false;
                                        st.active_magnet_uri = None;
                                        *error_poll.borrow_mut() = Some(err.to_string());
                                        window.refresh();
                                        true
                                    }
                                }
                            })
                            .unwrap_or(true);
                        if done {
                            return;
                        }
                        cx.background_executor().timer(MAGNET_POLL_INTERVAL).await;
                    }
                })
                .detach();
        })
    };

    if let Some(bytes) = initial_bytes {
        start_inspect_bytes(bytes, window, cx);
    } else if !initial_magnet.trim().is_empty() {
        start_magnet_load(window, cx);
    }

    let backend_add = Arc::clone(&backend);
    let backend_now = Arc::clone(&backend);

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            magnet_input.focus_handle(cx).focus(window, cx);
        }

        // Re-check `existing_files_at` off-UI with a short debounce whenever the
        // user edits or browses a different "Save in" folder while a preview is shown.
        let current_dir_raw = dir_input.read(cx).value().to_string();
        let recheck_job = {
            let mut st_mut = state.borrow_mut();
            if st_mut.preview.is_some() && current_dir_raw != st_mut.last_checked_dir {
                st_mut.last_checked_dir = current_dir_raw.clone();
                st_mut.dir_check_epoch += 1;
                let check_epoch = st_mut.dir_check_epoch;
                if let Ok(save_dir) = resolve_folder_input(&current_dir_raw) {
                    let files = st_mut
                        .preview
                        .as_ref()
                        .map(|pr| pr.files.clone())
                        .unwrap_or_default();
                    Some((check_epoch, save_dir, files))
                } else {
                    if let Some(pr) = st_mut.preview.as_mut() {
                        pr.existing_files.fill(false);
                    }
                    None
                }
            } else {
                None
            }
        };
        if let Some((check_epoch, save_dir, files)) = recheck_job {
            let st_weak = Rc::downgrade(&state);
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(DIR_RECHECK_DEBOUNCE).await;
                    let still_current = cx
                        .update(|_, _| {
                            st_weak
                                .upgrade()
                                .is_some_and(|s| s.borrow().dir_check_epoch == check_epoch)
                        })
                        .unwrap_or(false);
                    if !still_current {
                        return;
                    }
                    let existing = cx
                        .background_executor()
                        .spawn(async move { existing_files_at(&save_dir, &files) })
                        .await;
                    let _ = cx.update(|window, _| {
                        let Some(st_arc) = st_weak.upgrade() else {
                            return;
                        };
                        let mut st = st_arc.borrow_mut();
                        if st.dir_check_epoch != check_epoch {
                            return;
                        }
                        if let Some(pr) = st.preview.as_mut()
                            && pr.files.len() == existing.len()
                        {
                            pr.existing_files = existing;
                            window.refresh();
                        }
                    });
                })
                .detach();
        }

        let p = Palette::of(cx);
        let (is_loading, is_submitting, preview_clone, selected_files, active_magnet) = {
            let st_ref = state.borrow();
            (
                st_ref.loading_magnet || st_ref.loading_file,
                st_ref.submitting,
                st_ref.preview.clone(),
                st_ref.selected_files.clone(),
                st_ref.active_magnet_uri.clone(),
            )
        };

        let typed_magnet = magnet_input.read(cx).value().trim().to_string();
        let has_valid_magnet = typed_magnet.len() > 8
            && typed_magnet
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"));
        let can_load_magnet = has_valid_magnet
            && !is_submitting
            && (!is_loading || active_magnet.as_deref() != Some(typed_magnet.as_str()));
        let can_add_now = has_valid_magnet && preview_clone.is_none() && !is_submitting;
        let has_selected_files = preview_clone
            .as_ref()
            .is_some_and(|pr| pr.files.is_empty() || selected_files.iter().any(|&on| on));
        let can_confirm = preview_clone.as_ref().is_some_and(|pr| !pr.is_duplicate)
            && has_selected_files
            && !is_submitting
            && !is_loading;

        // File picker handler (reads file + inspects bytes off-UI).
        let pick_torrent_btn = {
            let inspect_fn = start_inspect_bytes.clone();
            let err_slot = error.clone();
            let st_pick = Rc::downgrade(&state);
            Button::new("add-torrent-pick-file")
                .outline()
                .h(px(34.))
                .disabled(is_submitting)
                .icon(icon(IconName::File, p.fg2))
                .label("Choose .torrent file")
                .on_click(move |_, window, cx| {
                    if st_pick.upgrade().is_none_or(|s| s.borrow().submitting) {
                        return;
                    }
                    let picked = cx.prompt_for_paths(PathPromptOptions {
                        files: true,
                        directories: false,
                        multiple: false,
                        prompt: None,
                    });
                    let inspect_fn = inspect_fn.clone();
                    let err_slot = err_slot.clone();
                    let st_done = st_pick.clone();
                    window
                        .spawn(cx, async move |cx| {
                            let picked = picked.await;
                            let path = match picked {
                                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                                Ok(Err(_)) => {
                                    let _ = cx.update(|window, _| {
                                        if st_done.upgrade().is_some() {
                                            *err_slot.borrow_mut() = Some(
                                                "This desktop has no file picker available.".into(),
                                            );
                                            window.refresh();
                                        }
                                    });
                                    return;
                                }
                                Ok(Ok(None)) | Err(_) => return,
                            };
                            let Some(path) = path else { return };
                            let read_res = cx
                                .background_executor()
                                .spawn(async move { std::fs::read(&path) })
                                .await;
                            let _ = cx.update(|window, cx| {
                                if st_done.upgrade().is_none() {
                                    return;
                                }
                                match read_res {
                                    Ok(bytes) => inspect_fn(bytes, window, cx),
                                    Err(err) => {
                                        *err_slot.borrow_mut() =
                                            Some(format!("Could not read .torrent file: {err}"));
                                        window.refresh();
                                    }
                                }
                            });
                        })
                        .detach();
                })
        };

        let load_magnet_btn = {
            let load_fn = start_magnet_load.clone();
            Button::new("add-torrent-load-magnet")
                .small()
                .label("Load")
                .disabled(!can_load_magnet)
                .on_click(move |_, window, cx| load_fn(window, cx))
        };

        // Preview card (files + existing-files non-blocking warning).
        let preview_section = preview_clone.as_ref().map(|pr| {
            let existing_count = pr.existing_files.iter().filter(|&&e| e).count();
            let st_all = state.clone();
            let st_none = state.clone();
            v_flex()
                .gap(px(10.))
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(pr.name.clone()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(13.))
                                .text_color(p.fg2)
                                .child(human_bytes(pr.total_size)),
                        ),
                )
                .when(existing_count > 0, |s| {
                    let msg = format!(
                        "{existing_count} file(s) already exist in this folder. Adding will verify and seed existing files without deleting them."
                    );
                    s.child(
                        h_flex()
                            .id("add-torrent-existing-warning")
                            .aria_label(msg.clone())
                            .test_support()
                            .px(px(12.))
                            .py(px(8.))
                            .gap(px(8.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(p.accent.opacity(0.5))
                            .bg(p.raise)
                            .text_size(px(12.))
                            .text_color(p.fg)
                            .child(icon(IconName::TriangleAlert, p.accent))
                            .child(div().flex_1().min_w_0().child(msg)),
                    )
                })
                .child(
                    h_flex()
                        .justify_between()
                        .text_size(px(12.))
                        .text_color(p.fg2)
                        .child(format!("{} file(s)", pr.files.len()))
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .child(
                                    Button::new("add-torrent-select-all")
                                        .ghost()
                                        .small()
                                        .label("All")
                                        .on_click(move |_, window, _| {
                                            st_all.borrow_mut().selected_files.fill(true);
                                            window.refresh();
                                        }),
                                )
                                .child(
                                    Button::new("add-torrent-select-none")
                                        .ghost()
                                        .small()
                                        .label("None")
                                        .on_click(move |_, window, _| {
                                            st_none.borrow_mut().selected_files.fill(false);
                                            window.refresh();
                                        }),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .id("add-torrent-files-list")
                        .max_h(px(160.))
                        .overflow_y_scroll()
                        .p(px(8.))
                        .gap(px(6.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(p.line)
                        .bg(p.bg)
                        .children(pr.files.iter().enumerate().map(|(i, f)| {
                            let checked = selected_files.get(i).copied().unwrap_or(true);
                            let st_chk = state.clone();
                            h_flex()
                                .gap(px(8.))
                                .child(
                                    Checkbox::new(SharedString::from(format!(
                                        "add-torrent-file-{}",
                                        f.index
                                    )))
                                    .checked(checked)
                                    .on_click(move |on, window, _| {
                                        if let Some(slot) =
                                            st_chk.borrow_mut().selected_files.get_mut(i)
                                        {
                                            *slot = *on;
                                        }
                                        window.refresh();
                                    }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(13.))
                                        .child(f.relative_path.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(12.))
                                        .text_color(p.fg3)
                                        .child(human_bytes(f.size)),
                                )
                        })),
                )
        });

        let loading_section = is_loading.then(|| {
            h_flex()
                .id("add-torrent-loading")
                .test_support()
                .px(px(12.))
                .py(px(10.))
                .gap(px(8.))
                .rounded(px(8.))
                .bg(p.bg)
                .border_1()
                .border_color(p.line)
                .text_size(px(13.))
                .text_color(p.fg2)
                .child(icon(IconName::Loader, p.accent))
                .child(if state.borrow().loading_magnet {
                    "Fetching metadata... You can wait or click Add now."
                } else {
                    "Reading .torrent file..."
                })
        });

        let paused_flag = start_paused.clone();

        // "Add now" button (magnet before metadata finishes arriving).
        let add_now_btn = can_add_now.then(|| {
            let (shell_now, backend_now, magnet_now, dir_now, paused_now, error_now, state_now) = (
                shell.clone(),
                Arc::clone(&backend_now),
                magnet_input.clone(),
                dir_input.clone(),
                start_paused.clone(),
                error.clone(),
                state.clone(),
            );
            div().flex_none().child(
                Button::new("add-torrent-add-now")
                    .outline()
                    .h(px(36.))
                    .label("Add now")
                    .on_click(move |_, window, cx| {
                        if state_now.borrow().submitting {
                            return;
                        }
                        let uri = magnet_now.read(cx).value().trim().to_string();
                        let save_dir = match resolve_folder_input(&dir_now.read(cx).value()) {
                            Ok(d) => d,
                            Err(msg) => {
                                *error_now.borrow_mut() = Some(msg);
                                window.refresh();
                                return;
                            }
                        };
                        let old_preview_id = {
                            let mut st = state_now.borrow_mut();
                            st.epoch += 1;
                            st.loading_magnet = false;
                            st.active_magnet_uri = None;
                            st.submitting = true;
                            st.active_preview.take().and_then(|mut g| g.take_id())
                        };
                        *error_now.borrow_mut() = None;
                        window.refresh();

                        let mut req = AddMagnetNowRequest::new(uri, save_dir);
                        req.start_paused = paused_now.get();
                        let b = Arc::clone(&backend_now);
                        let shell_done = shell_now.clone();
                        let err_done = error_now.clone();
                        let st_done = Rc::downgrade(&state_now);
                        window
                            .spawn(cx, async move |cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move {
                                        // Sequence cancel before add so libtorrent never sees
                                        // the preview handle still registered for the same hash.
                                        if let Some(pid) = old_preview_id {
                                            b.cancel_magnet_preview(pid);
                                        }
                                        b.add_magnet_now(req)
                                    })
                                    .await;
                                let _ = cx.update(|window, cx| {
                                    let still_open = if let Some(st_done) = st_done.upgrade() {
                                        st_done.borrow_mut().submitting = false;
                                        true
                                    } else {
                                        false
                                    };
                                    match res {
                                        Ok(id) => {
                                            shell_done.update(cx, |s, cx| {
                                                s.on_torrent_added(id, cx);
                                            });
                                            if still_open {
                                                window.close_dialog(cx);
                                            }
                                        }
                                        Err(err) if still_open => {
                                            *err_done.borrow_mut() = Some(err.to_string());
                                            window.refresh();
                                        }
                                        Err(_) => {}
                                    }
                                });
                            })
                            .detach();
                    }),
            )
        });

        // Main "Add torrent" button (submits parsed `.torrent` or completed magnet preview).
        let confirm_btn = {
            let (shell_ok, backend_ok, dir_ok, paused_ok, error_ok, state_ok) = (
                shell.clone(),
                Arc::clone(&backend_add),
                dir_input.clone(),
                start_paused.clone(),
                error.clone(),
                state.clone(),
            );
            Button::new("add-torrent-confirm")
                .primary()
                .h(px(36.))
                .disabled(!can_confirm)
                .icon(icon(IconName::Download, p.bg))
                .label("Add torrent")
                .on_click(move |_, window, cx| {
                    if state_ok.borrow().submitting {
                        return;
                    }
                    let save_dir = match resolve_folder_input(&dir_ok.read(cx).value()) {
                        Ok(d) => d,
                        Err(msg) => {
                            *error_ok.borrow_mut() = Some(msg);
                            window.refresh();
                            return;
                        }
                    };
                    let (preview, selected, source_magnet) = {
                        let mut st = state_ok.borrow_mut();
                        let Some(pr) = st.preview.clone() else {
                            return;
                        };
                        if !pr.files.is_empty() && !st.selected_files.iter().any(|&on| on) {
                            return;
                        }
                        st.submitting = true;
                        (
                            pr,
                            st.selected_files.clone(),
                            st.source_magnet_uri.clone(),
                        )
                    };
                    *error_ok.borrow_mut() = None;
                    window.refresh();

                    let file_priorities: Vec<(i32, u8)> = preview
                        .files
                        .iter()
                        .enumerate()
                        .map(|(i, f)| {
                            let prio = if selected.get(i).copied().unwrap_or(true) {
                                file_priority::NORMAL
                            } else {
                                file_priority::SKIP
                            };
                            (f.index, prio)
                        })
                        .collect();
                    let mut req = AddTorrentRequest::new(preview.torrent_bytes, save_dir);
                    req.start_paused = paused_ok.get();
                    req.file_priorities = file_priorities;
                    req.extra_trackers = preview.trackers;
                    req.magnet_uri = source_magnet;

                    let b = Arc::clone(&backend_ok);
                    let shell_done = shell_ok.clone();
                    let err_done = error_ok.clone();
                    let st_done = Rc::downgrade(&state_ok);
                    window
                        .spawn(cx, async move |cx| {
                            let res = cx
                                .background_executor()
                                .spawn(async move { b.add_torrent_bytes(req) })
                                .await;
                            let _ = cx.update(|window, cx| {
                                let still_open = if let Some(st_done) = st_done.upgrade() {
                                    st_done.borrow_mut().submitting = false;
                                    true
                                } else {
                                    false
                                };
                                match res {
                                    Ok(id) => {
                                        shell_done.update(cx, |s, cx| {
                                            s.on_torrent_added(id, cx);
                                        });
                                        if still_open {
                                            window.close_dialog(cx);
                                        }
                                    }
                                    Err(err) if still_open => {
                                        *err_done.borrow_mut() = Some(err.to_string());
                                        window.refresh();
                                    }
                                    Err(_) => {}
                                }
                            });
                        })
                        .detach();
                })
        };

        framed(dialog, 560., &p)
            .title(heading(
                IconName::HardDrive,
                "Add torrent".into(),
                "Paste a magnet link or choose a .torrent file".into(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(14.))
                    .child(field(
                        "Magnet link",
                        Input::new(&magnet_input)
                            .id("add-torrent-magnet-input")
                            .min_h(px(38.))
                            .prefix(icon(IconName::Link, p.fg3))
                            .suffix(load_magnet_btn),
                        &p,
                    ))
                    .child(h_flex().gap(px(10.)).child(pick_torrent_btn))
                    .children(loading_section)
                    .children(preview_section)
                    .child(folder_field(
                        "add-torrent-dir-input",
                        "Save in",
                        &dir_input,
                        &error,
                        &p,
                    ))
                    .child(
                        Checkbox::new("add-torrent-start-paused")
                            .label("Start paused")
                            .checked(paused_flag.get())
                            .on_click(move |checked, window, _| {
                                paused_flag.set(*checked);
                                window.refresh();
                            }),
                    )
                    .children(error_line(&error, &p)),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        div().flex_none().child(
                            DialogClose::new().child(
                                Button::new("add-torrent-cancel")
                                    .outline()
                                    .h(px(36.))
                                    .label("Cancel"),
                            ),
                        ),
                    )
                    .children(add_now_btn)
                    .child(div().flex_none().child(confirm_btn)),
            )
    });
}

/// Asks before removing a torrent; "Also delete downloaded files" defaults to OFF.
pub fn open_remove_torrent_dialog(
    shell: Entity<AppShell>,
    row: TorrentSnapshot,
    window: &mut Window,
    cx: &mut App,
) {
    let delete_files = Rc::new(Cell::new(false));
    let id = row.id;
    let name = row.name.clone();

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let (del_flag, del_ok) = (delete_files.clone(), delete_files.clone());
        let shell_ok = shell.clone();

        framed(dialog, 460., &p)
            .title(heading(
                IconName::Trash,
                "Remove torrent".into(),
                name.clone(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(14.))
                    .child(div().text_color(p.fg2).child(
                        "Removes the torrent from your list. Pre-existing and shared files are always kept.",
                    ))
                    .child(
                        Checkbox::new("torrent-remove-delete-files")
                            .label("Also delete downloaded files")
                            .checked(del_flag.get())
                            .on_click(move |checked, window, _| {
                                del_flag.set(*checked);
                                window.refresh();
                            }),
                    ),
            )
            .footer(footer(
                "torrent-remove-cancel",
                Button::new("torrent-remove-confirm")
                    .danger()
                    .label("Remove"),
            ))
            .on_ok(move |_, _, cx| {
                shell_ok.update(cx, |s, cx| s.torrent_remove(id, del_ok.get(), cx));
                true
            })
    });
}

const UPLOAD_PRESETS: [(&str, &str, u64); 5] = [
    ("torrent-up-unlimited", "None", 0),
    ("torrent-up-256k", "256 KiB/s", 256 * 1024),
    ("torrent-up-512k", "512 KiB/s", 512 * 1024),
    ("torrent-up-1m", "1 MiB/s", 1024 * 1024),
    ("torrent-up-5m", "5 MiB/s", 5 * 1024 * 1024),
];

/// Sets separate Download and Upload caps for all torrents (`None`) or one torrent (`Some(id)`).
pub fn open_torrent_speed_limit_dialog(
    shell: Entity<AppShell>,
    target: Option<TorrentId>,
    window: &mut Window,
    cx: &mut App,
) {
    if shell.read(cx).torrent_backend().is_none() {
        shell.update(cx, |s, cx| {
            s.set_status("Torrents are unavailable right now.", true, cx);
        });
        return;
    }
    let kib_text = |bps: u64| match bps / 1024 {
        0 => String::new(),
        kib => kib.to_string(),
    };
    let (cur_down, cur_up, note) = match target {
        Some(id) => {
            let s = shell.read(cx);
            let (d, u) = s.torrent_rate_limit_of(id);
            let name = s
                .torrent_row(id)
                .map(|r| r.name.clone())
                .unwrap_or_else(|| "Selected torrent".into());
            (d, u, name)
        }
        None => {
            let ts = shell.read(cx).torrent_settings();
            (
                ts.download_limit_bps,
                ts.upload_limit_bps,
                "Shared by all torrents (separate from HTTP downloads)".into(),
            )
        }
    };

    let down_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(kib_text(cur_down))
            .placeholder("No limit")
    });
    let up_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(kib_text(cur_up))
            .placeholder("No limit")
    });
    let error = ErrorSlot::default();

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let typed_down = down_input.read(cx).value().trim().to_string();
        let typed_up = up_input.read(cx).value().trim().to_string();

        let down_presets =
            segments(&p)
                .w_full()
                .children(SPEED_PRESETS.map(|(raw_id, label, bps)| {
                    let id = format!("torrent-down-{}", raw_id.trim_start_matches("speed-"));
                    let inp = down_input.clone();
                    segment(id, typed_down == kib_text(bps), &p)
                        .flex_1()
                        .px(px(4.))
                        .on_click(move |_, window, cx| {
                            let text = kib_text(bps);
                            inp.update(cx, |i, cx| i.set_value(text, window, cx));
                        })
                        .child(label)
                }));
        let up_presets = segments(&p)
            .w_full()
            .children(UPLOAD_PRESETS.map(|(id, label, bps)| {
                let inp = up_input.clone();
                segment(id, typed_up == kib_text(bps), &p)
                    .flex_1()
                    .px(px(4.))
                    .on_click(move |_, window, cx| {
                        let text = kib_text(bps);
                        inp.update(cx, |i, cx| i.set_value(text, window, cx));
                    })
                    .child(label)
            }));

        let (down_ok, up_ok, error_ok, shell_ok) = (
            down_input.clone(),
            up_input.clone(),
            error.clone(),
            shell.clone(),
        );

        framed(dialog, 500., &p)
            .title(heading(
                IconName::Gauge,
                "Torrent speed limits".into(),
                note.clone(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(14.))
                    .child(field(
                        "Download limit (KiB/s)",
                        v_flex().gap(px(8.)).child(down_presets).child(
                            Input::new(&down_input)
                                .id("torrent-speed-down-input")
                                .min_h(px(38.)),
                        ),
                        &p,
                    ))
                    .child(field(
                        "Upload limit (KiB/s)",
                        v_flex().gap(px(8.)).child(up_presets).child(
                            Input::new(&up_input)
                                .id("torrent-speed-up-input")
                                .min_h(px(38.)),
                        ),
                        &p,
                    ))
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "torrent-speed-close",
                Button::new("torrent-speed-apply")
                    .primary()
                    .label("Set limits"),
            ))
            .on_ok(move |_, _, cx| {
                let parse_kib = |s: &str| -> Result<u64, ()> {
                    if s.is_empty() {
                        Ok(0)
                    } else {
                        s.parse::<u64>().map_err(|_| ())
                    }
                };
                let down_s = down_ok.read(cx).value().trim().to_string();
                let up_s = up_ok.read(cx).value().trim().to_string();
                let (Ok(down_kib), Ok(up_kib)) = (parse_kib(&down_s), parse_kib(&up_s)) else {
                    *error_ok.borrow_mut() =
                        Some("Enter whole numbers in KiB/s, or leave empty for no limit.".into());
                    return false;
                };
                shell_ok.update(cx, |s, cx| {
                    s.set_torrent_speed_limits(
                        target,
                        down_kib.saturating_mul(1024),
                        up_kib.saturating_mul(1024),
                        cx,
                    );
                });
                true
            })
    });
}

/// Moves a healthy torrent (`move_storage(fail_if_exist)`) or points a
/// `Missing files` torrent at the folder where its files live.
pub fn open_change_torrent_folder_dialog(
    shell: Entity<AppShell>,
    row: TorrentSnapshot,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(backend) = shell.read(cx).torrent_backend() else {
        return;
    };
    let id = row.id;
    let is_missing = row.state == TorrentState::MissingFiles;
    let current = short_dir(&row.save_dir);
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(current));
    let error = ErrorSlot::default();
    let busy = Rc::new(Cell::new(false));
    let title = if is_missing {
        "Change save folder"
    } else {
        "Move torrent files"
    };
    let note = if is_missing {
        "Choose the folder that already holds this torrent's files. Existing files are kept if you remove it later."
    } else {
        "Moves files to a new folder without overwriting any existing files there."
    };

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let (dir_ok, error_ok, shell_ok, backend_ok, busy_ok) = (
            dir_input.clone(),
            error.clone(),
            shell.clone(),
            Arc::clone(&backend),
            busy.clone(),
        );
        let confirm = Button::new("torrent-move-confirm")
            .primary()
            .h(px(36.))
            .disabled(busy.get())
            .label(if is_missing { "Locate" } else { "Move" })
            .on_click(move |_, window, cx| {
                if busy_ok.get() {
                    return;
                }
                let dir = match resolve_folder_input(&dir_ok.read(cx).value()) {
                    Ok(d) => d,
                    Err(msg) => {
                        *error_ok.borrow_mut() = Some(msg);
                        window.refresh();
                        return;
                    }
                };
                busy_ok.set(true);
                *error_ok.borrow_mut() = None;
                window.refresh();

                let b = Arc::clone(&backend_ok);
                let shell_done = shell_ok.clone();
                let err_done = error_ok.clone();
                let busy_done = Rc::downgrade(&busy_ok);
                window
                    .spawn(cx, async move |cx| {
                        let res = cx
                            .background_executor()
                            .spawn(async move { b.change_save_folder(id, dir) })
                            .await;
                        let _ = cx.update(|window, cx| {
                            let still_open = if let Some(busy_done) = busy_done.upgrade() {
                                busy_done.set(false);
                                true
                            } else {
                                false
                            };
                            match res {
                                Ok(()) => {
                                    shell_done.update(cx, |s, cx| {
                                        s.refresh_torrent_snapshot(std::time::Instant::now());
                                        cx.notify();
                                    });
                                    if still_open {
                                        window.close_dialog(cx);
                                    }
                                }
                                Err(err) if still_open => {
                                    *err_done.borrow_mut() = Some(err.to_string());
                                    window.refresh();
                                }
                                Err(_) => {}
                            }
                        });
                    })
                    .detach();
            });

        framed(dialog, 480., &p)
            .title(heading(
                IconName::FolderOpen,
                title.into(),
                row.name.clone(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(14.))
                    .child(div().text_size(px(13.)).text_color(p.fg2).child(note))
                    .child(folder_field(
                        "torrent-move-dir-input",
                        "Folder",
                        &dir_input,
                        &error,
                        &p,
                    ))
                    .children(error_line(&error, &p)),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        div().flex_none().child(
                            DialogClose::new().child(
                                Button::new("torrent-move-cancel")
                                    .outline()
                                    .h(px(36.))
                                    .label("Cancel"),
                            ),
                        ),
                    )
                    .child(div().flex_none().child(confirm)),
            )
    });
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SeedMode {
    GlobalDefault,
    RatioOne,
    StopAtFinish,
    SeedForever,
    Custom,
}

/// Edits either the global default seeding policy (`None`) or one torrent's
/// seeding limits (`Some(id)`).
pub fn open_seeding_limits_dialog(
    shell: Entity<AppShell>,
    target: Option<TorrentId>,
    window: &mut Window,
    cx: &mut App,
) {
    let (init_mode, init_ratio, init_mins, note) = match target {
        Some(id) => {
            let row = shell.read(cx).torrent_row(id).cloned();
            let (mode, ratio, mins, name) = match row {
                Some(r) => {
                    let mode = if r.ignore_seeding_limits {
                        SeedMode::SeedForever
                    } else if r.max_ratio.is_none() && r.max_seed_minutes.is_none() {
                        SeedMode::GlobalDefault
                    } else if r.max_ratio == Some(0.0) && r.max_seed_minutes.is_none() {
                        SeedMode::StopAtFinish
                    } else if r.max_ratio == Some(1.0) && r.max_seed_minutes.is_none() {
                        SeedMode::RatioOne
                    } else {
                        SeedMode::Custom
                    };
                    (mode, r.max_ratio, r.max_seed_minutes, r.name)
                }
                None => (SeedMode::GlobalDefault, None, None, "Torrent".into()),
            };
            (mode, ratio, mins, name)
        }
        None => {
            let ts = shell.read(cx).torrent_settings();
            let mode = if ts.default_max_ratio.is_none() && ts.default_max_seed_minutes.is_none() {
                SeedMode::SeedForever
            } else if ts.default_max_ratio == Some(0.0) && ts.default_max_seed_minutes.is_none() {
                SeedMode::StopAtFinish
            } else if ts.default_max_ratio == Some(1.0) && ts.default_max_seed_minutes.is_none() {
                SeedMode::RatioOne
            } else {
                SeedMode::Custom
            };
            (
                mode,
                ts.default_max_ratio,
                ts.default_max_seed_minutes,
                "Default policy for torrents without a custom limit".into(),
            )
        }
    };

    let mode = Rc::new(Cell::new(init_mode));
    let ratio_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(init_ratio.map(|r| format!("{r:.2}")).unwrap_or_default())
            .placeholder("e.g. 1.5")
    });
    let mins_input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(init_mins.map(|m| m.to_string()).unwrap_or_default())
            .placeholder("No time limit")
    });
    let error = ErrorSlot::default();

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let cur = mode.get();
        let mut choices: Vec<(&'static str, &'static str, SeedMode)> = Vec::new();
        if target.is_some() {
            choices.push(("seed-mode-default", "Default", SeedMode::GlobalDefault));
        }
        choices.extend([
            ("seed-mode-ratio1", "Ratio 1.0", SeedMode::RatioOne),
            ("seed-mode-stop0", "Stop at 100%", SeedMode::StopAtFinish),
            ("seed-mode-forever", "Forever", SeedMode::SeedForever),
            ("seed-mode-custom", "Custom", SeedMode::Custom),
        ]);
        let mode_bar =
            segments(&p)
                .w_full()
                .children(choices.into_iter().map(|(id, label, value)| {
                    let mode_click = mode.clone();
                    segment(id, cur == value, &p)
                        .flex_1()
                        .px(px(4.))
                        .on_click(move |_, window, _| {
                            mode_click.set(value);
                            window.refresh();
                        })
                        .child(label)
                }));

        let (mode_ok, ratio_ok, mins_ok, err_ok, shell_ok) = (
            mode.clone(),
            ratio_input.clone(),
            mins_input.clone(),
            error.clone(),
            shell.clone(),
        );

        framed(dialog, 520., &p)
            .title(heading(
                IconName::ArrowUp,
                "Seeding limits".into(),
                note.clone(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(14.))
                    .child(mode_bar)
                    .when(cur == SeedMode::Custom, |s| {
                        s.child(field(
                            "Stop at share ratio (empty for none)",
                            Input::new(&ratio_input)
                                .id("seed-ratio-input")
                                .min_h(px(38.)),
                            &p,
                        ))
                        .child(field(
                            "Stop after seeding minutes (empty for none)",
                            Input::new(&mins_input)
                                .id("seed-minutes-input")
                                .min_h(px(38.)),
                            &p,
                        ))
                    })
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "seed-cancel",
                Button::new("seed-apply").primary().label("Save"),
            ))
            .on_ok(move |_, _, cx| {
                let chosen = mode_ok.get();
                let (ratio, mins, ignore_forever) = match chosen {
                    SeedMode::GlobalDefault => (None, None, false),
                    SeedMode::RatioOne => (Some(1.0), None, false),
                    SeedMode::StopAtFinish => (Some(0.0), None, false),
                    SeedMode::SeedForever => (None, None, true),
                    SeedMode::Custom => {
                        let r_str = ratio_ok.read(cx).value().trim().to_string();
                        let m_str = mins_ok.read(cx).value().trim().to_string();
                        let ratio = if r_str.is_empty() {
                            None
                        } else {
                            match r_str.parse::<f64>() {
                                Ok(v) if v.is_finite() && v >= 0.0 => Some(v),
                                _ => {
                                    *err_ok.borrow_mut() =
                                        Some("Enter a valid ratio (0 or higher).".into());
                                    return false;
                                }
                            }
                        };
                        let mins = if m_str.is_empty() {
                            None
                        } else {
                            match m_str.parse::<u32>() {
                                Ok(v) => Some(v),
                                Err(_) => {
                                    *err_ok.borrow_mut() =
                                        Some("Enter whole minutes (0 or higher).".into());
                                    return false;
                                }
                            }
                        };
                        if ratio.is_none() && mins.is_none() {
                            *err_ok.borrow_mut() =
                                Some("Enter a share ratio or minutes, or choose Forever.".into());
                            return false;
                        }
                        (ratio, mins, false)
                    }
                };
                match target {
                    Some(id) => {
                        shell_ok.update(cx, |s, cx| {
                            if ignore_forever {
                                s.torrent_set_ignore_seeding(id, true, cx);
                            } else {
                                s.torrent_set_seeding_limits(id, ratio, mins, cx);
                            }
                        });
                    }
                    None => {
                        shell_ok.update(cx, |s, cx| {
                            s.update_torrent_settings(
                                move |ts| {
                                    ts.default_max_ratio = ratio;
                                    ts.default_max_seed_minutes = mins;
                                },
                                cx,
                            );
                        });
                    }
                }
                true
            })
    });
}

/// Changes the default save folder for new torrents (Settings).
pub fn open_torrent_folder_dialog(shell: Entity<AppShell>, window: &mut Window, cx: &mut App) {
    let current = short_dir(&shell.read(cx).torrent_settings().default_dir);
    let dir_input = cx.new(|cx| InputState::new(window, cx).default_value(current));
    let error = ErrorSlot::default();

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let (dir_ok, error_ok, shell_ok) = (dir_input.clone(), error.clone(), shell.clone());

        framed(dialog, 460., &p)
            .title(heading(
                IconName::FolderOpen,
                "Torrent folder".into(),
                "New torrents are saved here by default".into(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(16.))
                    .child(folder_field(
                        "settings-torrent-dir-input",
                        "Folder",
                        &dir_input,
                        &error,
                        &p,
                    ))
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "torrent-folder-cancel",
                Button::new("torrent-folder-save").primary().label("Save"),
            ))
            .on_ok(
                move |_, _, cx| match resolve_folder_input(&dir_ok.read(cx).value()) {
                    Ok(dir) => {
                        shell_ok.update(cx, |s, cx| {
                            s.update_torrent_settings(move |ts| ts.default_dir = dir, cx);
                        });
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

/// Changes the BitTorrent listening port (Settings).
pub fn open_torrent_port_dialog(shell: Entity<AppShell>, window: &mut Window, cx: &mut App) {
    let current = shell.read(cx).torrent_settings().listen_port.to_string();
    let port_input = cx.new(|cx| InputState::new(window, cx).default_value(current));
    let error = ErrorSlot::default();

    window.open_dialog(cx, move |dialog, _, cx| {
        let p = Palette::of(cx);
        let (port_ok, error_ok, shell_ok) = (port_input.clone(), error.clone(), shell.clone());

        framed(dialog, 420., &p)
            .title(heading(
                IconName::Network,
                "Listening port".into(),
                "Port for incoming BitTorrent connections (1–65535)".into(),
                &p,
            ))
            .child(
                v_flex()
                    .gap(px(14.))
                    .child(field(
                        "Port",
                        Input::new(&port_input)
                            .id("settings-torrent-port-input")
                            .min_h(px(38.)),
                        &p,
                    ))
                    .children(error_line(&error, &p)),
            )
            .footer(footer(
                "torrent-port-cancel",
                Button::new("torrent-port-save").primary().label("Save"),
            ))
            .on_ok(move |_, _, cx| {
                let raw = port_ok.read(cx).value().trim().to_string();
                match raw.parse::<u16>() {
                    Ok(port) if port > 0 => {
                        shell_ok.update(cx, |s, cx| {
                            s.update_torrent_settings(move |ts| ts.listen_port = port, cx);
                        });
                        true
                    }
                    _ => {
                        *error_ok.borrow_mut() =
                            Some("Enter a port number from 1 to 65535.".into());
                        false
                    }
                }
            })
    });
}

#[cfg(test)]
mod tests {
    use super::extract_magnet_uri;

    #[test]
    fn extract_magnet_uri_handles_multibyte_utf8_and_case_variants() {
        assert_eq!(extract_magnet_uri("中文中文中文"), None);
        assert_eq!(extract_magnet_uri("ééééé 🚀🎉✨ magnet:?"), None);
        assert_eq!(
            extract_magnet_uri(
                "中文前缀 MAGNET:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
            )
            .as_deref(),
            Some("MAGNET:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
        );
    }
}
