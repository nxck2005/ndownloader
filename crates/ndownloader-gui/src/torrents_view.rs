//! Torrents page: status filter enum, roomy list, compact table, and empty/error states.

use crate::app::{AppShell, on_click_open, page_title};
use crate::format::{
    clamp_fraction, count_of, format_percent, human_bytes, human_eta, human_rate, human_ratio,
    short_dir,
};
use crate::torrent_dialogs::{
    magnet_link_for_row, open_add_torrent_dialog, open_change_torrent_folder_dialog,
    open_remove_torrent_dialog, open_seeding_limits_dialog, open_torrent_speed_limit_dialog,
};
use crate::ui::{Palette, empty_art, icon, icon_tile, keycap, piece_strip, segment, segments};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _,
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
use ndownloader_torrent::manager::{TorrentSnapshot, TorrentState};
use ndownloader_torrent::store::{StopReason, TorrentId};
use std::rc::Rc;

/// Sidebar filters on the Torrents tab.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TorrentFilter {
    All,
    Downloading,
    Seeding,
    Completed,
    Paused,
    Checking,
    MissingFiles,
    Errored,
}

impl TorrentFilter {
    pub const ALL: [Self; 8] = [
        Self::All,
        Self::Downloading,
        Self::Seeding,
        Self::Completed,
        Self::Paused,
        Self::Checking,
        Self::MissingFiles,
        Self::Errored,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::All => "nav-torrent-all",
            Self::Downloading => "nav-torrent-downloading",
            Self::Seeding => "nav-torrent-seeding",
            Self::Completed => "nav-torrent-completed",
            Self::Paused => "nav-torrent-paused",
            Self::Checking => "nav-torrent-checking",
            Self::MissingFiles => "nav-torrent-missing",
            Self::Errored => "nav-torrent-errored",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::All => "All torrents",
            Self::Downloading => "Downloading",
            Self::Seeding => "Seeding",
            Self::Completed => "Completed",
            Self::Paused => "Paused",
            Self::Checking => "Checking",
            Self::MissingFiles => "Missing files",
            Self::Errored => "Errored",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::All => IconName::HardDrive,
            Self::Downloading => IconName::ArrowDown,
            Self::Seeding => IconName::ArrowUp,
            Self::Completed => IconName::CircleCheck,
            Self::Paused => IconName::Pause,
            Self::Checking => IconName::RefreshCw,
            Self::MissingFiles => IconName::FolderOpen,
            Self::Errored => IconName::TriangleAlert,
        }
    }

    pub fn matches(self, row: &TorrentSnapshot) -> bool {
        match self {
            Self::All => true,
            Self::Downloading => matches!(
                row.state,
                TorrentState::Downloading
                    | TorrentState::FetchingMetadata
                    | TorrentState::Queued
                    | TorrentState::Stalled
            ),
            Self::Seeding => row.state == TorrentState::Seeding,
            Self::Completed => row.state == TorrentState::Completed,
            Self::Paused => row.state == TorrentState::Paused,
            Self::Checking => row.state == TorrentState::Checking,
            Self::MissingFiles => row.state == TorrentState::MissingFiles,
            Self::Errored => {
                row.state == TorrentState::Errored
                    || (row.state == TorrentState::Deleting && row.error.is_some())
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum TableFit {
    All,
    NoTotals,
    NameAndState,
}

impl TableFit {
    fn for_width(page: f32) -> Self {
        match page {
            920.0.. => Self::All,
            620.0.. => Self::NoTotals,
            _ => Self::NameAndState,
        }
    }

    fn progress_width(self) -> f32 {
        match self {
            Self::All => 240.,
            Self::NoTotals => 170.,
            Self::NameAndState => 110.,
        }
    }
}

pub fn torrent_state_icon(state: TorrentState) -> IconName {
    match state {
        TorrentState::FetchingMetadata => IconName::Loader,
        TorrentState::Checking => IconName::RefreshCw,
        TorrentState::Queued | TorrentState::Stalled => IconName::Clock,
        TorrentState::Downloading => IconName::ArrowDown,
        TorrentState::Seeding => IconName::ArrowUp,
        TorrentState::Paused => IconName::Pause,
        TorrentState::Completed => IconName::CircleCheck,
        TorrentState::MissingFiles => IconName::FolderOpen,
        TorrentState::Errored => IconName::TriangleAlert,
        TorrentState::Deleting => IconName::Trash,
    }
}

pub fn torrent_state_color(state: TorrentState, p: &Palette) -> Hsla {
    match state {
        TorrentState::MissingFiles | TorrentState::Errored => p.bad,
        TorrentState::Downloading | TorrentState::Seeding => p.fg,
        _ => p.fg2,
    }
}

pub fn render_torrents(
    shell: &AppShell,
    p: &Palette,
    window: &Window,
    cx: &mut Context<AppShell>,
) -> impl IntoElement + use<> {
    if let Some(err) = shell.torrent_init_error() {
        return render_unavailable(err, p).into_any_element();
    }
    if !shell.has_torrents() {
        return render_empty(p, cx).into_any_element();
    }

    let layout = shell.list_layout();
    let fit = TableFit::for_width(shell.page_width(window));
    let visible = shell.visible_torrent_indices().to_vec();

    let page = v_flex()
        .size_full()
        .child(render_torrent_heading(shell, p, cx));
    if visible.is_empty() {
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

    let row_height = match layout {
        ListLayout::Roomy => 78.,
        ListLayout::Compact => 45.,
    };
    let heights = vec![size(px(0.), px(row_height)); visible.len()];

    page.when(layout == ListLayout::Compact, |s| {
        s.child(render_table_header(fit, p))
    })
    .child(
        v_virtual_list(
            cx.entity(),
            "torrents-list",
            Rc::new(heights),
            move |shell, range, _, cx| {
                let p = Palette::of(cx);
                range
                    .filter_map(|i| visible.get(i).copied())
                    .map(|idx| render_torrent_row(shell, idx, layout, fit, &p, cx))
                    .collect()
            },
        )
        .flex_1()
        .min_h_0(),
    )
    .into_any_element()
}

fn render_unavailable(err: &str, p: &Palette) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .px(px(32.))
        .gap(px(14.))
        .child(icon(IconName::TriangleAlert, p.bad).size(px(32.)))
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .child("Torrents could not start"),
        )
        .child(
            div()
                .max_w(px(460.))
                .text_center()
                .text_color(p.fg2)
                .child(err.to_string()),
        )
}

fn render_empty(p: &Palette, cx: &mut Context<AppShell>) -> impl IntoElement + use<> {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap(px(28.))
        .child(empty_art(p))
        .child(
            v_flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(17.))
                        .font_weight(FontWeight::MEDIUM)
                        .child("No torrents yet"),
                )
                .child(
                    div()
                        .text_color(p.fg2)
                        .child("Add a magnet link or .torrent file, or paste a magnet link."),
                ),
        )
        .child(
            Button::new("empty-add-torrent")
                .primary()
                .h(px(38.))
                .icon(icon(IconName::Plus, p.bg))
                .label("Add torrent")
                .child(keycap("N"))
                .on_click(on_click_open(cx, |shell, window, cx| {
                    open_add_torrent_dialog(shell, String::new(), window, cx);
                })),
        )
}

fn summary(shell: &AppShell) -> String {
    let indices = shell.visible_torrent_indices();
    let rows: Vec<_> = indices
        .iter()
        .filter_map(|&i| shell.torrent_row_at(i))
        .collect();
    let count = |test: fn(&TorrentSnapshot) -> bool| rows.iter().filter(|r| test(r)).count();
    let parts: Vec<String> = [
        (
            count(|r| r.state == TorrentState::Downloading),
            "downloading",
        ),
        (count(|r| r.state == TorrentState::Seeding), "seeding"),
        (
            count(|r| r.state == TorrentState::FetchingMetadata),
            "fetching metadata",
        ),
        (count(|r| r.state == TorrentState::Checking), "checking"),
        (count(|r| r.state == TorrentState::Paused), "paused"),
        (
            count(|r| r.state == TorrentState::MissingFiles),
            "missing files",
        ),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    if parts.is_empty() {
        count_of(rows.len(), "torrent")
    } else {
        parts.join(", ")
    }
}

fn render_torrent_heading(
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
        .child(page_title(shell.torrent_filter().title()))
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
                    "torrent-layout-roomy",
                    ListLayout::Roomy,
                    IconName::LayoutList,
                    "Roomy list",
                    cx,
                ))
                .child(choice(
                    "torrent-layout-compact",
                    ListLayout::Compact,
                    IconName::List,
                    "Compact table",
                    cx,
                )),
        )
}

fn render_torrent_row(
    shell: &AppShell,
    idx: usize,
    layout: ListLayout,
    fit: TableFit,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> AnyElement {
    let Some(row) = shell.torrent_row_at(idx) else {
        return div().into_any_element();
    };
    let id = row.id;
    let raise = p.raise;
    let down = shell.torrent_down_speed(id);
    let up = shell.torrent_up_speed(id);
    let eta = torrent_eta(row, shell.torrent_eta_speed(id));

    let base = h_flex()
        .id(SharedString::from(format!("torrent-row-{}", id.0)))
        .test_support()
        .w_full()
        .px(px(12.))
        .cursor_pointer()
        .map(|s| {
            if shell.is_torrent_selected(id) {
                s.bg(raise.opacity(0.6))
            } else {
                s.hover(move |s| s.bg(raise.opacity(0.35)))
            }
        })
        .on_click(cx.listener(move |this, _, _, cx| this.select_torrent_row(id, cx)));

    let filled = match layout {
        ListLayout::Roomy => roomy_row(base, row, down, up, eta, p),
        ListLayout::Compact => compact_row(base, row, down, up, eta, fit, p),
    };
    let entity = cx.entity();
    div()
        .w_full()
        .px(px(12.))
        .child(
            filled
                .child(row_button(row, p, cx))
                .context_menu(move |menu, _, cx| torrent_row_menu(menu, &entity, id, cx)),
        )
        .into_any_element()
}

fn roomy_row<E: ParentElement + Styled + FluentBuilder>(
    base: E,
    row: &TorrentSnapshot,
    down: f64,
    up: f64,
    eta: Option<String>,
    p: &Palette,
) -> E {
    let state_color = torrent_state_color(row.state, p);
    let status_text = torrent_status_line_text(row);

    base.h(px(76.))
        .gap(px(14.))
        .rounded(px(12.))
        .child(icon_tile(torrent_state_icon(row.state), p))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(6.))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(row.name.clone()),
                        )
                        .when(row.is_private, |s| {
                            s.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.raise)
                                    .text_size(px(11.))
                                    .text_color(p.fg2)
                                    .child("Private"),
                            )
                        }),
                )
                .child(torrent_progress_strip(row, 64, p))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap(px(6.))
                        .text_size(px(13.))
                        .text_color(state_color)
                        .child(icon(torrent_state_icon(row.state), state_color).size(px(14.)))
                        .child(div().min_w_0().truncate().child(status_text)),
                ),
        )
        .child(
            v_flex()
                .w(px(136.))
                .flex_shrink_0()
                .items_end()
                .gap(px(2.))
                .when(down > 0.0, |s| {
                    s.child(
                        div()
                            .text_size(px(13.))
                            .child(format!("↓ {}", human_rate(down))),
                    )
                })
                .when(up > 0.0, |s| {
                    s.child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.fg2)
                            .child(format!("↑ {}", human_rate(up))),
                    )
                })
                .children(eta.map(|left| {
                    div()
                        .text_size(px(12.))
                        .text_color(p.fg2)
                        .child(format!("{left} left"))
                }))
                .when(down <= 0.0 && up <= 0.0, |s| {
                    s.child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.fg3)
                            .child(format!("Ratio {}", human_ratio(row.share_ratio))),
                    )
                }),
        )
}

fn compact_row<E: ParentElement + Styled + FluentBuilder>(
    base: E,
    row: &TorrentSnapshot,
    down: f64,
    up: f64,
    eta: Option<String>,
    fit: TableFit,
    p: &Palette,
) -> E {
    let pct = format!("{}%", format_percent(row.progress as f64));
    let state_color = torrent_state_color(row.state, p);
    let state_text = match row.state {
        TorrentState::Downloading => pct,
        TorrentState::Errored => row
            .error
            .clone()
            .unwrap_or_else(|| row.state.label().to_string()),
        other => other.label().to_string(),
    };
    let size_text = (row.total_wanted > 0).then(|| human_bytes(row.total_wanted));
    let cells = if fit == TableFit::All { 24 } else { 14 };

    base.h(px(45.))
        .border_b_1()
        .border_color(p.line)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .pr(px(14.))
                .gap(px(10.))
                .child(icon(torrent_state_icon(row.state), state_color))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(row.name.clone()),
                ),
        )
        .child(
            h_flex()
                .w(px(fit.progress_width()))
                .flex_shrink_0()
                .pr(px(12.))
                .gap(px(10.))
                .when(fit != TableFit::NameAndState, |s| {
                    s.child(
                        div()
                            .flex_shrink_0()
                            .w(px(cells as f32 * 5.0))
                            .child(torrent_progress_strip(row, cells, p)),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .text_color(state_color)
                        .child(state_text),
                ),
        )
        .when(fit == TableFit::All, |s| {
            s.child(number_cell(86., size_text, p.fg2))
        })
        .when(fit != TableFit::NameAndState, |s| {
            let down_txt = (down > 0.0).then(|| human_rate(down));
            let up_txt = (up > 0.0).then(|| human_rate(up));
            s.child(number_cell(96., down_txt, p.fg))
                .child(number_cell(92., up_txt, p.fg2).pr(px(8.)))
        })
        .when(fit == TableFit::All, |s| {
            s.child(number_cell(58., Some(human_ratio(row.share_ratio)), p.fg2))
                .child(number_cell(84., eta, p.fg2))
        })
}

fn number_cell(width: f32, text: Option<String>, color: Hsla) -> Div {
    div()
        .w(px(width))
        .flex_shrink_0()
        .text_right()
        .text_size(px(13.))
        .text_color(color)
        .children(text)
}

fn render_table_header(fit: TableFit, p: &Palette) -> Div {
    let col = |w, label: &str| number_cell(w, Some(label.to_string()), p.fg3);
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
        .when(fit == TableFit::All, |s| s.child(col(86., "Size")))
        .when(fit != TableFit::NameAndState, |s| {
            s.child(col(96., "Down")).child(col(92., "Up").pr(px(8.)))
        })
        .when(fit == TableFit::All, |s| {
            s.child(col(58., "Ratio")).child(col(84., "ETA"))
        })
        .child(div().w(px(44.)))
}

fn torrent_progress_strip(row: &TorrentSnapshot, cells: usize, p: &Palette) -> Div {
    let frac = clamp_fraction(row.progress as f64);
    let lit = (frac * cells as f64).round() as usize;
    let fill_color = match row.state {
        TorrentState::Downloading | TorrentState::Seeding | TorrentState::Completed => p.accent,
        TorrentState::MissingFiles | TorrentState::Errored => p.bad,
        _ => p.fg3,
    };
    let colors = (0..cells)
        .map(|i| if i < lit { fill_color } else { p.cell })
        .collect();
    div().w_full().child(piece_strip(colors))
}

fn torrent_status_line_text(row: &TorrentSnapshot) -> String {
    let done = human_bytes(row.total_wanted_done);
    let total = human_bytes(row.total_wanted);
    let ratio = human_ratio(row.share_ratio);
    match row.state {
        TorrentState::FetchingMetadata => "Fetching metadata...".into(),
        TorrentState::Checking => format!("Checking ({}%)", format_percent(row.progress as f64)),
        TorrentState::Downloading => format!(
            "{done} of {total} • {} seeds, {} peers",
            row.num_seeds, row.num_peers
        ),
        TorrentState::Stalled => format!("Stalled • {done} of {total} • {} peers", row.num_peers),
        TorrentState::Seeding => format!("Seeding • Ratio {ratio} • {} peers", row.num_peers),
        TorrentState::Completed => {
            format!("Completed • Ratio {ratio} • {}", short_dir(&row.save_dir))
        }
        TorrentState::Paused => {
            if row.total_wanted > 0 {
                format!("Paused • {done} of {total}")
            } else {
                "Paused".into()
            }
        }
        TorrentState::Queued => {
            if row.total_wanted > 0 {
                format!("Queued • {total}")
            } else {
                "Queued".into()
            }
        }
        TorrentState::MissingFiles => row
            .error
            .clone()
            .unwrap_or_else(|| format!("Files missing in {}", short_dir(&row.save_dir))),
        TorrentState::Errored => row.error.clone().unwrap_or_else(|| "Torrent error".into()),
        TorrentState::Deleting => row
            .error
            .clone()
            .unwrap_or_else(|| "Deleting files...".into()),
    }
}

pub fn torrent_eta(row: &TorrentSnapshot, eta_bps: f64) -> Option<String> {
    if row.state != TorrentState::Downloading || row.total_wanted == 0 {
        return None;
    }
    let remaining = row.total_wanted.checked_sub(row.total_wanted_done)?;
    human_eta(remaining, eta_bps)
}

fn row_button(
    row: &TorrentSnapshot,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> impl IntoElement + use<> {
    let id = row.id;
    let row_clone = row.clone();
    let has_metadata = row.has_metadata;
    let (name, tip) = match row.state {
        TorrentState::Deleting => (IconName::RotateCw, "Retry delete"),
        TorrentState::MissingFiles => (IconName::FolderOpen, "Locate files"),
        TorrentState::Errored if has_metadata => (IconName::RotateCw, "Force Recheck"),
        TorrentState::Errored => (IconName::Play, "Resume"),
        TorrentState::Paused => (IconName::Play, "Resume"),
        TorrentState::Completed => (IconName::Play, "Keep seeding"),
        _ => (IconName::Pause, "Pause"),
    };
    let state = row.state;
    let disabled = state == TorrentState::Deleting && row.deleting_in_flight;

    Button::new(SharedString::from(format!("torrent-row-action-{}", id.0)))
        .ghost()
        .disabled(disabled)
        .icon(icon(name, p.fg2))
        .tooltip(tip)
        .on_click(on_click_open(cx, move |shell, window, cx| match state {
            TorrentState::Deleting => {
                shell.update(cx, |s, cx| s.torrent_retry_delete(id, cx));
            }
            TorrentState::MissingFiles => {
                open_change_torrent_folder_dialog(shell, row_clone.clone(), window, cx);
            }
            TorrentState::Errored if has_metadata => {
                shell.update(cx, |s, cx| s.torrent_force_recheck(id, cx));
            }
            TorrentState::Errored | TorrentState::Paused | TorrentState::Completed => {
                shell.update(cx, |s, cx| s.torrent_resume(id, cx));
            }
            _ => {
                shell.update(cx, |s, cx| s.torrent_pause(id, cx));
            }
        }))
}

fn torrent_row_menu(
    menu: PopupMenu,
    entity: &Entity<AppShell>,
    id: TorrentId,
    cx: &App,
) -> PopupMenu {
    let Some(row) = entity.read(cx).torrent_row(id).cloned() else {
        return menu;
    };
    let show_resume = row.stop_reason.is_stopped()
        || matches!(
            row.state,
            TorrentState::MissingFiles | TorrentState::Errored
        );
    let is_deleting = row.state == TorrentState::Deleting;
    let deleting_in_flight = row.deleting_in_flight;
    let magnet = entity
        .read(cx)
        .torrent_details_for(id)
        .map(|d| d.magnet_uri.clone())
        .filter(|u| !u.is_empty())
        .or_else(|| magnet_link_for_row(&row));

    let pause_label = if row.stop_reason == StopReason::SeedingLimit {
        "Keep seeding"
    } else if show_resume {
        "Resume"
    } else {
        "Pause"
    };

    let (e1, e2, e3, e4, e5, e6, e7, e8) = (
        entity.clone(),
        entity.clone(),
        entity.clone(),
        entity.clone(),
        entity.clone(),
        entity.clone(),
        entity.clone(),
        entity.clone(),
    );
    let (r_move, r_rem) = (row.clone(), row.clone());
    let ready_to_open = row.ready_to_open;
    let has_metadata = row.has_metadata;
    let is_missing = row.state == TorrentState::MissingFiles;

    menu.when(!is_deleting, |m| {
        m.item(PopupMenuItem::new(pause_label).on_click(move |_, _, cx| {
            e1.update(cx, |s, cx| {
                if show_resume {
                    s.torrent_resume(id, cx);
                } else {
                    s.torrent_pause(id, cx);
                }
            });
        }))
    })
    .when(has_metadata && !is_deleting, |m| {
        m.item(
            PopupMenuItem::new("Force Recheck").on_click(move |_, _, cx| {
                e2.update(cx, |s, cx| s.torrent_force_recheck(id, cx));
            }),
        )
    })
    .when(!is_deleting, |m| {
        let label = if is_missing {
            "Change save folder..."
        } else {
            "Move save folder..."
        };
        m.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
            open_change_torrent_folder_dialog(e3.clone(), r_move.clone(), window, cx);
        }))
        .item(
            PopupMenuItem::new("Seeding limits...").on_click(move |_, window, cx| {
                open_seeding_limits_dialog(e4.clone(), Some(id), window, cx);
            }),
        )
    })
    .when(has_metadata && !is_deleting, |m| {
        m.item(
            PopupMenuItem::new("Speed limit...").on_click(move |_, window, cx| {
                open_torrent_speed_limit_dialog(e5.clone(), Some(id), window, cx);
            }),
        )
    })
    .when_some(magnet, |m, uri| {
        m.item(
            PopupMenuItem::new("Copy magnet link").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(uri.clone()));
                e6.update(cx, |s, cx| s.set_status("Copied magnet link", false, cx));
            }),
        )
    })
    .when(!is_deleting, |m| {
        m.item(
            PopupMenuItem::new(if ready_to_open {
                "Open folder"
            } else {
                "Open folder (waiting for disk flush)"
            })
            .disabled(!ready_to_open)
            .on_click(move |_, _, cx| {
                e7.update(cx, |s, cx| s.open_torrent_folder(id, cx));
            }),
        )
    })
    .when(is_deleting, |m| {
        let e_retry = entity.clone();
        m.item(
            PopupMenuItem::new("Retry delete")
                .disabled(deleting_in_flight)
                .on_click(move |_, _, cx| {
                    e_retry.update(cx, |s, cx| s.torrent_retry_delete(id, cx));
                }),
        )
    })
    .separator()
    .item(
        PopupMenuItem::new("Remove...")
            .disabled(deleting_in_flight)
            .on_click(move |_, window, cx| {
                open_remove_torrent_dialog(e8.clone(), r_rem.clone(), window, cx);
            }),
    )
}
