//! Downloads page: the roomy list, the compact table, and the empty screen.

use crate::app::{AppShell, NavSection, on_click_open, page_title};
use crate::dialogs::{open_cancel_dialog, open_remove_dialog, open_speed_limit_dialog};
use crate::format::{
    count_of, display_name, human_bytes, human_duration_secs, human_eta, human_rate, is_connecting,
    progress_fraction, status_text,
};
use crate::ui::{
    Palette, category_icon, empty_art, icon, icon_tile, keycap, piece_strip, segment, segments,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    tooltip::Tooltip,
    v_flex, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, Div, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement as _, Styled, TestSupportExt as _, Window, div, px, size,
};
use ndownloader_core::store::ListLayout;
use ndownloader_core::{DownloadId, DownloadSnapshot, DownloadState};
use std::rc::Rc;

/// Which columns the table has room for.
#[derive(Clone, Copy, PartialEq)]
enum TableFit {
    All,
    /// Leaves out size and time left.
    NoTotals,
    /// Only the name and the state, for a small window with the details open.
    NameAndState,
}

impl TableFit {
    fn for_width(page: f32) -> Self {
        match page {
            860.0.. => Self::All,
            560.0.. => Self::NoTotals,
            _ => Self::NameAndState,
        }
    }

    fn progress_width(self) -> f32 {
        match self {
            Self::All => 300.,
            Self::NoTotals => 190.,
            Self::NameAndState => 110.,
        }
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Heading(&'static str, f32),
    Row(usize),
}

pub fn render_downloads(
    shell: &AppShell,
    p: &Palette,
    window: &Window,
    cx: &mut Context<AppShell>,
) -> impl IntoElement + use<> {
    if !shell.has_downloads() {
        return render_empty(p, cx).into_any_element();
    }
    let layout = shell.list_layout();
    let fit = TableFit::for_width(shell.page_width(window));
    let (running, ended) = shell.visible_rows();

    let page = v_flex().size_full().child(render_heading(shell, p, cx));
    if running.is_empty() && ended.is_empty() {
        let text = if shell.search_query().is_empty() {
            "Nothing here yet"
        } else {
            "Nothing matches your search"
        };
        return page
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .text_color(p.fg2)
                    .child(text),
            )
            .into_any_element();
    }

    let grouped = layout == ListLayout::Roomy && !running.is_empty() && !ended.is_empty();
    let mut entries = Vec::with_capacity(running.len() + ended.len() + 2);
    for (heading, rows) in [("In progress", running), ("Ended", ended)] {
        if grouped {
            let height = if entries.is_empty() { 28. } else { 44. };
            entries.push(Entry::Heading(heading, height));
        }
        entries.extend(rows.into_iter().map(Entry::Row));
    }
    let heights = entries
        .iter()
        .map(|entry| size(px(0.), px(entry_height(shell, *entry, layout))))
        .collect();

    page.when(layout == ListLayout::Compact, |s| {
        s.child(render_table_header(fit, p))
    })
    .child(
        v_virtual_list(
            cx.entity(),
            "downloads-list",
            Rc::new(heights),
            move |shell, range, _, cx| {
                let p = Palette::of(cx);
                range
                    .filter_map(|i| entries.get(i))
                    .map(|entry| match *entry {
                        Entry::Heading(text, _) => group_heading(text, &p).into_any_element(),
                        Entry::Row(idx) => render_row(shell, idx, layout, fit, &p, cx),
                    })
                    .collect()
            },
        )
        .flex_1()
        .min_h_0(),
    )
    .into_any_element()
}

fn entry_height(shell: &AppShell, entry: Entry, layout: ListLayout) -> f32 {
    match (entry, layout) {
        (Entry::Heading(_, height), _) => height,
        (Entry::Row(_), ListLayout::Compact) => 45.,
        (Entry::Row(idx), ListLayout::Roomy) => {
            let ended = shell.row_at(idx).is_some_and(|r| r.state.is_terminal());
            if ended { 66. } else { 78. }
        }
    }
}

fn group_heading(text: &'static str, p: &Palette) -> Div {
    div()
        .flex()
        .size_full()
        .items_end()
        .px(px(24.))
        .pb(px(8.))
        .text_size(px(13.))
        .text_color(p.fg3)
        .child(text)
}

/// `2 downloading, 1 connecting`, or how many there are when nothing runs.
fn summary(shell: &AppShell) -> String {
    let (running, ended) = shell.visible_rows();
    let rows: Vec<_> = running.iter().filter_map(|&i| shell.row_at(i)).collect();
    let count = |test: fn(&DownloadSnapshot) -> bool| rows.iter().filter(|r| test(r)).count();
    let parts: Vec<String> = [
        (
            count(|r| r.state == DownloadState::Running && !is_connecting(r)),
            "downloading",
        ),
        (count(is_connecting), "connecting"),
        (count(|r| r.state == DownloadState::Queued), "queued"),
        (count(|r| r.state == DownloadState::Paused), "paused"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    if parts.is_empty() {
        count_of(ended.len(), "download")
    } else {
        parts.join(", ")
    }
}

fn render_heading(
    shell: &AppShell,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> impl IntoElement + use<> {
    let current = shell.list_layout();
    let choice = |id: &'static str, layout, name, tip: &'static str, cx: &mut Context<AppShell>| {
        let on = current == layout;
        segment(id, on, p)
            .px(px(8.))
            .aria_label(tip)
            .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_settings(|s| s.list_layout = layout, cx);
            }))
            .child(icon(name, if on { p.fg } else { p.fg3 }))
    };

    h_flex()
        .flex_shrink_0()
        .h(px(68.))
        .px(px(24.))
        .gap(px(12.))
        .child(page_title(shell.section().title()))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(p.fg2)
                .child(summary(shell)),
        )
        .child(
            segments(p)
                .child(choice(
                    "layout-roomy",
                    ListLayout::Roomy,
                    IconName::LayoutList,
                    "Roomy list",
                    cx,
                ))
                .child(choice(
                    "layout-compact",
                    ListLayout::Compact,
                    IconName::List,
                    "Compact table",
                    cx,
                )),
        )
}

fn render_row(
    shell: &AppShell,
    idx: usize,
    layout: ListLayout,
    fit: TableFit,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> AnyElement {
    let Some(row) = shell.row_at(idx) else {
        return div().into_any_element();
    };
    let id = row.id;
    let raise = p.raise;
    let speed = if row.state == DownloadState::Running {
        shell.speed_of(id)
    } else {
        0.0
    };
    let left = time_left(row, shell.eta_speed_of(id));
    let base = h_flex()
        .id(SharedString::from(format!("download-row-{}", id.0)))
        .test_support()
        .w_full()
        .px(px(12.))
        .cursor_pointer()
        .map(|s| {
            if shell.is_selected(id) {
                s.bg(raise.opacity(0.6))
            } else {
                s.hover(move |s| s.bg(raise.opacity(0.35)))
            }
        })
        .on_click(cx.listener(move |this, _, _, cx| this.select_row(id, cx)));
    let filled = match layout {
        ListLayout::Roomy => roomy_row(base, row, speed, left, p),
        ListLayout::Compact => compact_row(base, row, speed, left, fit, p),
    };
    let entity = cx.entity();
    div()
        .w_full()
        .px(px(12.))
        .child(
            filled
                .child(row_button(row, p, cx))
                .context_menu(move |menu, _, cx| row_menu(menu, &entity, id, cx)),
        )
        .into_any_element()
}

fn roomy_row<E: ParentElement + Styled + FluentBuilder>(
    base: E,
    row: &DownloadSnapshot,
    speed: f64,
    left: Option<String>,
    p: &Palette,
) -> E {
    let ended = row.state.is_terminal();

    base.h(px(if ended { 64. } else { 76. }))
        .gap(px(14.))
        .rounded(px(12.))
        .child(icon_tile(category_icon(row.category), p))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(if ended { 2. } else { 6. }))
                .child(name_label(row))
                .when(!ended, |s| s.children(row_strip(row, 64, p)))
                .child(status_line(row, status_text(row), p).text_size(px(13.))),
        )
        .when(!ended, |s| {
            s.child(
                v_flex()
                    .w(px(104.))
                    .flex_shrink_0()
                    .items_end()
                    .when(speed > 0.0, |s| s.child(human_rate(speed)))
                    .children(left.map(|left| {
                        div()
                            .text_size(px(13.))
                            .text_color(p.fg2)
                            .child(format!("{left} left"))
                    })),
            )
        })
}

fn compact_row<E: ParentElement + Styled + FluentBuilder>(
    base: E,
    row: &DownloadSnapshot,
    speed: f64,
    left: Option<String>,
    fit: TableFit,
    p: &Palette,
) -> E {
    let ended = row.state.is_terminal();
    let state = match (
        &row.state,
        progress_fraction(row.progress.done, row.progress.total),
    ) {
        (DownloadState::Running, _) if row.progress.retry.is_some() => {
            let seconds = row.progress.retry.map_or(0, |r| r.seconds);
            format!("Retry in {}", human_duration_secs(seconds))
        }
        (DownloadState::Running, Some(f)) => format!("{:.0}%", (f * 100.).floor()),
        (DownloadState::Running, None) if !is_connecting(row) => human_bytes(row.progress.done),
        (DownloadState::Running, None) => "Connecting".to_string(),
        (DownloadState::Done, _) => "Finished".to_string(),
        (DownloadState::Failed { message }, _) => message.clone(),
        (state, _) => state.label().to_string(),
    };
    let size = row
        .progress
        .total
        .filter(|&t| t > 0)
        .or_else(|| (row.state == DownloadState::Done).then_some(row.progress.done))
        .map(human_bytes);
    let cells = if fit == TableFit::All { 32 } else { 16 };

    base.h(px(45.))
        .border_b_1()
        .border_color(p.line)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .pr(px(16.))
                .gap(px(12.))
                .child(icon(category_icon(row.category), p.fg3))
                .child(name_label(row).min_w_0()),
        )
        .child(
            h_flex()
                .w(px(fit.progress_width()))
                .flex_shrink_0()
                .pr(px(12.))
                .gap(px(12.))
                .when(!ended && fit != TableFit::NameAndState, |s| {
                    s.children(
                        row_strip(row, cells, p).map(|strip| {
                            div().flex_shrink_0().w(px(cells as f32 * 5.5)).child(strip)
                        }),
                    )
                })
                .child(status_line(row, state, p).flex_1()),
        )
        .when(fit == TableFit::All, |s| {
            s.child(number_cell(92., size, p.fg2))
        })
        .when(fit != TableFit::NameAndState, |s| {
            let rate = (speed > 0.0).then(|| human_rate(speed));
            s.child(number_cell(112., rate, p.fg))
        })
        .when(fit == TableFit::All, |s| {
            s.child(number_cell(104., left, p.fg2))
        })
}

fn number_cell(width: f32, text: Option<String>, color: Hsla) -> Div {
    div()
        .w(px(width))
        .flex_shrink_0()
        .text_right()
        .text_color(color)
        .children(text)
}

fn render_table_header(fit: TableFit, p: &Palette) -> Div {
    let number = |width, text: &str| number_cell(width, Some(text.to_string()), p.fg3);
    h_flex()
        .flex_shrink_0()
        .h(px(36.))
        .mx(px(12.))
        .px(px(12.))
        .border_b_1()
        .border_color(p.line)
        .text_size(px(13.))
        .text_color(p.fg3)
        .child(div().flex_1().child("Name"))
        .child(div().w(px(fit.progress_width())).child("Progress"))
        .when(fit == TableFit::All, |s| s.child(number(92., "Size")))
        .when(fit != TableFit::NameAndState, |s| {
            s.child(number(112., "Speed"))
        })
        .when(fit == TableFit::All, |s| s.child(number(104., "Time left")))
        .child(div().w(px(52.)))
}

fn name_label(row: &DownloadSnapshot) -> Div {
    div()
        .truncate()
        .font_weight(FontWeight::MEDIUM)
        .child(display_name(row))
}

/// Text for the state, with an icon where the row has no pieces to show it.
fn status_line(row: &DownloadSnapshot, text: String, p: &Palette) -> Div {
    let (mark, color) = match row.state {
        DownloadState::Failed { .. } => (Some(IconName::TriangleAlert), p.bad),
        DownloadState::Done => (Some(IconName::Check), p.fg2),
        DownloadState::Canceled => (Some(IconName::X), p.fg2),
        _ => (None, p.fg2),
    };
    h_flex()
        .min_w_0()
        .gap(px(6.))
        .text_color(color)
        .children(mark.map(|name| icon(name, color).size(px(14.))))
        .child(div().min_w_0().truncate().child(text))
}

/// Progress as `cells` pieces, or `None` when the size is unknown.
fn row_strip(
    row: &DownloadSnapshot,
    cells: usize,
    p: &Palette,
) -> Option<impl IntoElement + use<>> {
    let fraction = match progress_fraction(row.progress.done, row.progress.total) {
        Some(fraction) => fraction,
        None if row.progress.done == 0 => 0.0,
        None => return None,
    };
    let live =
        row.state == DownloadState::Running && !is_connecting(row) && row.progress.retry.is_none();
    let saved = (fraction * cells as f64).floor() as usize;
    let colors = (0..cells)
        .map(|i| match (i < saved, live) {
            (true, true) => p.accent,
            (true, false) => p.fg3,
            (false, true) if i < saved + 2 => p.head,
            (false, _) => p.cell,
        })
        .collect();
    Some(piece_strip(colors))
}

fn time_left(row: &DownloadSnapshot, speed: f64) -> Option<String> {
    human_eta(row.progress.total?.checked_sub(row.progress.done)?, speed)
}

/// The one thing you most likely want to do with a row in this state.
fn row_button(row: &DownloadSnapshot, p: &Palette, cx: &mut Context<AppShell>) -> impl IntoElement {
    type Act = fn(&mut AppShell, DownloadId, &mut Context<AppShell>);
    let (name, tip, act): (_, _, Act) = match row.state {
        DownloadState::Paused => (IconName::Play, "Resume", AppShell::toggle_pause),
        DownloadState::Done => (
            IconName::FolderOpen,
            "Show in folder",
            AppShell::show_in_folder,
        ),
        DownloadState::Failed { .. } | DownloadState::Canceled => {
            (IconName::RotateCw, "Try again", AppShell::retry)
        }
        _ => (IconName::Pause, "Pause", AppShell::toggle_pause),
    };
    let id = row.id;
    h_flex().w(px(52.)).flex_shrink_0().justify_end().child(
        Button::new(SharedString::from(format!("row-action-{}", id.0)))
            .ghost()
            .icon(icon(name, p.fg2))
            .tooltip(tip)
            .on_click(cx.listener(move |this, _, _, cx| {
                // Do not also select the row underneath.
                cx.stop_propagation();
                act(this, id, cx);
            })),
    )
}

fn row_menu(menu: PopupMenu, shell: &Entity<AppShell>, id: DownloadId, cx: &App) -> PopupMenu {
    let Some(row) = shell.read(cx).row(id).cloned() else {
        return menu;
    };
    let item = |label: &'static str,
                name: IconName,
                act: fn(&mut AppShell, DownloadId, &mut Context<AppShell>)| {
        let shell = shell.clone();
        PopupMenuItem::new(label)
            .icon(name)
            .on_click(move |_, _, cx| shell.update(cx, |s, cx| act(s, id, cx)))
    };
    let (cancel_shell, cancel_row) = (shell.clone(), row.clone());
    let cancel = PopupMenuItem::new("Cancel")
        .icon(IconName::X)
        .on_click(move |_, window, cx| {
            open_cancel_dialog(cancel_shell.clone(), cancel_row.clone(), window, cx);
        });
    let menu = match row.state {
        DownloadState::Done => menu
            .item(item(
                "Show in folder",
                IconName::FolderOpen,
                AppShell::show_in_folder,
            ))
            .item(item("Download again", IconName::RotateCw, AppShell::retry)),
        DownloadState::Failed { .. } | DownloadState::Canceled => {
            menu.item(item("Try again", IconName::RotateCw, AppShell::retry))
        }
        DownloadState::Paused => menu
            .item(item("Resume", IconName::Play, AppShell::toggle_pause))
            .item(cancel),
        _ => menu
            .item(item("Pause", IconName::Pause, AppShell::toggle_pause))
            .item(cancel),
    };

    let url = row.request.url.clone();
    let limit_shell = shell.clone();
    let remove_shell = shell.clone();
    menu.separator()
        .item(
            PopupMenuItem::new("Speed limit")
                .icon(IconName::Gauge)
                .disabled(row.state.is_terminal())
                .on_click(move |_, window, cx| {
                    open_speed_limit_dialog(limit_shell.clone(), Some(id), window, cx);
                }),
        )
        .item(
            PopupMenuItem::new("Copy link")
                .icon(IconName::Copy)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                }),
        )
        .separator()
        .item(
            PopupMenuItem::new("Remove")
                .icon(IconName::Trash)
                .on_click(move |_, window, cx| {
                    open_remove_dialog(remove_shell.clone(), row.clone(), window, cx);
                }),
        )
}

fn render_empty(p: &Palette, cx: &mut Context<AppShell>) -> impl IntoElement + use<> {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .px(px(24.))
        .child(empty_art(p))
        .child(
            div()
                .pt(px(40.))
                .text_size(px(24.))
                .line_height(px(32.))
                .font_weight(FontWeight::MEDIUM)
                .child("No downloads yet"),
        )
        .child(
            div()
                .max_w(px(420.))
                .pt(px(8.))
                .text_center()
                .text_size(px(15.))
                .line_height(px(22.))
                .text_color(p.fg2)
                .child(
                    "Paste a link here, or set up your browser and its downloads will open in ndownloader.",
                ),
        )
        .child(
            h_flex()
                .pt(px(32.))
                .gap(px(8.))
                .child(
                    Button::new("empty-paste")
                        .primary()
                        .h(px(38.))
                        .icon(icon(IconName::Clipboard, p.bg))
                        .label("Paste a link")
                        .child(keycap("V"))
                        .on_click(on_click_open(cx, AppShell::paste_links)),
                )
                .child(
                    Button::new("empty-browser")
                        .outline()
                        .h(px(38.))
                        .icon(icon(IconName::Puzzle, p.fg2))
                        .label("Set up a browser")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_section(NavSection::Settings, cx);
                        })),
                ),
        )
}
