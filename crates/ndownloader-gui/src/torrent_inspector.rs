//! qBittorrent-style 4-tab right-hand inspector for the selected torrent:
//! General (+ piece map grid), Files (checkboxes + priorities), Trackers (add/remove),
//! and Peers.

use crate::app::{AppShell, on_click_open};
use crate::format::{
    format_percent, human_bytes, human_duration_secs, human_rate, human_ratio, progress_fraction,
    short_dir,
};
use crate::torrent_dialogs::{
    open_change_torrent_folder_dialog, open_remove_torrent_dialog, open_seeding_limits_dialog,
    open_torrent_speed_limit_dialog,
};
use crate::torrents_view::{torrent_eta, torrent_state_color, torrent_state_icon};
use crate::ui::{Palette, icon, piece_grid, segment, segments};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    clipboard::Clipboard,
    h_flex,
    input::Input,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px,
    relative,
};
use ndownloader_torrent::file_priority;
use ndownloader_torrent::manager::{
    TorrentDetails, TorrentFileSnapshot, TorrentSnapshot, TorrentState,
};
use ndownloader_torrent::store::StopReason;

const MAP_COLS: usize = 24;
const MAX_CELLS: usize = MAP_COLS * 12;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TorrentInspectorTab {
    #[default]
    General,
    Files,
    Trackers,
    Peers,
}

impl TorrentInspectorTab {
    const ALL: [Self; 4] = [Self::General, Self::Files, Self::Trackers, Self::Peers];

    fn id(self) -> &'static str {
        match self {
            Self::General => "torrent-tab-general",
            Self::Files => "torrent-tab-files",
            Self::Trackers => "torrent-tab-trackers",
            Self::Peers => "torrent-tab-peers",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Files => "Files",
            Self::Trackers => "Trackers",
            Self::Peers => "Peers",
        }
    }
}

/// Folds `piece_states` (0/1 per piece) into at most `MAX_CELLS` squares.
fn fold_torrent_pieces(piece_states: &[u8]) -> Vec<bool> {
    let total = piece_states.len();
    if total == 0 {
        return Vec::new();
    }
    let cells = total.min(MAX_CELLS);
    (0..cells)
        .map(|cell| {
            let start = cell * total / cells;
            let end = ((cell + 1) * total / cells).max(start + 1).min(total);
            piece_states[start..end].iter().all(|&b| b != 0)
        })
        .collect()
}

/// Formats `libtorrent::peer_flags_t` bits (matching `libtorrent/peer_info.hpp` 2.1.3).
fn format_peer_flags(flags: u32) -> String {
    let mut tags = Vec::new();
    if flags & (1 << 0) != 0 {
        tags.push("I"); // interesting
    }
    if flags & (1 << 1) != 0 {
        tags.push("C"); // choked
    }
    if flags & (1 << 2) != 0 {
        tags.push("i"); // remote_interested
    }
    if flags & (1 << 3) != 0 {
        tags.push("c"); // remote_choked
    }
    if flags & (1 << 10) != 0 {
        tags.push("S"); // seed
    }
    if flags & (1 << 17) != 0 {
        tags.push("uTP"); // utp_socket
    }
    if flags & (1 << 18) != 0 {
        tags.push("SSL"); // ssl_socket
    }
    if flags & ((1 << 19) | (1 << 20)) != 0 {
        tags.push("E"); // rc4_encrypted | plaintext_encrypted
    }
    if tags.is_empty() {
        "-".into()
    } else {
        tags.join(" ")
    }
}

pub fn render_torrent_inspector(
    shell: &AppShell,
    row: &TorrentSnapshot,
    details: Option<&TorrentDetails>,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> Div {
    let active_tab = shell.torrent_inspector_tab();

    let tab_bar = segments(p)
        .w_full()
        .children(TorrentInspectorTab::ALL.map(|tab| {
            let selected = active_tab == tab;
            segment(tab.id(), selected, p)
                .flex_1()
                .px(px(4.))
                .text_size(px(12.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_torrent_inspector_tab(tab, cx);
                }))
                .child(tab.label())
        }));

    let body = match active_tab {
        TorrentInspectorTab::General => render_general(shell, row, details, p, cx),
        TorrentInspectorTab::Files => render_files(row, details, p, cx),
        TorrentInspectorTab::Trackers => render_trackers(shell, row, details, p, cx),
        TorrentInspectorTab::Peers => render_peers(details, p),
    };

    v_flex()
        .h_full()
        .flex_shrink_0()
        .bg(p.card)
        .border_l_1()
        .border_color(p.line)
        .child(
            h_flex()
                .flex_shrink_0()
                .pt(px(14.))
                .pb(px(10.))
                .pl(px(20.))
                .pr(px(14.))
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(15.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(row.name.clone()),
                )
                .child(
                    Button::new("close-torrent-inspector")
                        .ghost()
                        .icon(icon(IconName::X, p.fg2))
                        .tooltip("Close details")
                        .on_click(cx.listener(|this, _, _, cx| this.close_torrent_details(cx))),
                ),
        )
        .child(div().flex_shrink_0().px(px(20.)).pb(px(12.)).child(tab_bar))
        .child(
            v_flex()
                .id("torrent-details-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(20.))
                .pb(px(16.))
                .child(body),
        )
        .child(render_actions(row, p, cx))
}

fn render_general(
    shell: &AppShell,
    row: &TorrentSnapshot,
    details: Option<&TorrentDetails>,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> Div {
    let id = row.id;
    let pct = format_percent(row.progress as f64);
    let down = shell.torrent_down_speed(id);
    let up = shell.torrent_up_speed(id);
    let eta = torrent_eta(row, shell.torrent_eta_speed(id));
    let state_color = torrent_state_color(row.state, p);

    let line = |label: &'static str, value: String| {
        h_flex()
            .min_h(px(26.))
            .gap(px(12.))
            .justify_between()
            .child(div().flex_shrink_0().text_color(p.fg3).child(label))
            .child(div().min_w_0().truncate().child(value))
    };

    let piece_section = details.and_then(|d| {
        if d.piece_states.is_empty() {
            return None;
        }
        let lit = if matches!(
            row.state,
            TorrentState::Downloading | TorrentState::Seeding | TorrentState::Completed
        ) {
            p.accent
        } else {
            p.fg3
        };
        let colors = fold_torrent_pieces(&d.piece_states)
            .into_iter()
            .map(|have| if have { lit } else { p.cell })
            .collect();
        Some(
            v_flex()
                .gap(px(10.))
                .pb(px(16.))
                .child(piece_grid(colors, MAP_COLS, 14., 2.))
                .child(
                    h_flex()
                        .justify_between()
                        .text_size(px(12.))
                        .text_color(p.fg2)
                        .child(
                            h_flex()
                                .gap(px(12.))
                                .child(
                                    h_flex()
                                        .gap(px(5.))
                                        .child(div().size(px(8.)).bg(lit))
                                        .child("Saved"),
                                )
                                .child(
                                    h_flex()
                                        .gap(px(5.))
                                        .child(div().size(px(8.)).bg(p.cell))
                                        .child("Waiting"),
                                ),
                        )
                        .child(format!("{} / {} pieces", row.num_pieces, row.total_pieces)),
                ),
        )
    });

    let error_section = row.error.as_ref().map(|err| {
        let row_move = row.clone();
        v_flex()
            .mb(px(14.))
            .p(px(10.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(p.raise)
            .border_1()
            .border_color(p.bad.opacity(0.45))
            .child(
                h_flex()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .text_color(p.bad)
                    .child(icon(IconName::TriangleAlert, p.bad).size(px(14.)))
                    .child(div().flex_1().min_w_0().child(err.clone())),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .when(row.state == TorrentState::MissingFiles, |s| {
                        s.child(
                            Button::new("torrent-quick-change-folder")
                                .outline()
                                .small()
                                .label("Change folder")
                                .on_click(on_click_open(cx, move |shell, window, cx| {
                                    open_change_torrent_folder_dialog(
                                        shell,
                                        row_move.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .when(row.state == TorrentState::Deleting, |s| {
                        s.child(
                            Button::new("torrent-quick-retry-delete")
                                .outline()
                                .small()
                                .disabled(row.deleting_in_flight)
                                .label("Retry delete")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.torrent_retry_delete(id, cx);
                                })),
                        )
                    })
                    .when(
                        row.has_metadata
                            && !matches!(
                                row.state,
                                TorrentState::Deleting | TorrentState::MissingFiles
                            ),
                        |s| {
                            s.child(
                                Button::new("torrent-quick-recheck")
                                    .outline()
                                    .small()
                                    .label("Force Recheck")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.torrent_force_recheck(id, cx);
                                    })),
                            )
                        },
                    ),
            )
    });

    let ratio_label = if row.ignore_seeding_limits {
        format!("{} (keep seeding)", human_ratio(row.share_ratio))
    } else if let Some(limit) = row.max_ratio {
        format!("{} / {limit:.2}", human_ratio(row.share_ratio))
    } else {
        human_ratio(row.share_ratio)
    };
    let (dl_cap, ul_cap) = shell.torrent_rate_limit_of(id);
    let cap_label = match (dl_cap > 0, ul_cap > 0) {
        (false, false) => "None".into(),
        (true, false) => format!("↓ {}", human_rate(dl_cap as f64)),
        (false, true) => format!("↑ {}", human_rate(ul_cap as f64)),
        (true, true) => format!(
            "↓ {} / ↑ {}",
            human_rate(dl_cap as f64),
            human_rate(ul_cap as f64)
        ),
    };
    let fg2 = p.fg2;
    let row_move_fact = row.clone();

    let hash_row = |label: &'static str, key: &'static str, hash: String| {
        let short = if hash.len() > 16 {
            format!("{}…{}", &hash[..8], &hash[hash.len() - 6..])
        } else {
            hash.clone()
        };
        h_flex()
            .min_h(px(26.))
            .gap(px(8.))
            .justify_between()
            .child(div().flex_shrink_0().text_color(p.fg3).child(label))
            .child(
                h_flex()
                    .gap(px(6.))
                    .child(div().text_size(px(12.)).child(short))
                    .child(Clipboard::new(key).value(hash)),
            )
    };

    v_flex()
        .gap(px(2.))
        .child(
            v_flex().pt(px(6.)).pb(px(16.)).gap(px(6.)).child(
                h_flex()
                    .items_end()
                    .justify_between()
                    .child(
                        h_flex()
                            .items_baseline()
                            .child(
                                div()
                                    .text_size(px(40.))
                                    .line_height(px(44.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(pct.to_string()),
                            )
                            .child(div().text_size(px(20.)).text_color(p.fg2).child("%")),
                    )
                    .child(
                        v_flex()
                            .items_end()
                            .gap(px(2.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .text_size(px(13.))
                                    .text_color(state_color)
                                    .child(
                                        icon(torrent_state_icon(row.state), state_color)
                                            .size(px(14.)),
                                    )
                                    .child(row.state.label()),
                            )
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
                            })),
                    ),
            ),
        )
        .children(error_section)
        .children(piece_section)
        .child(
            v_flex()
                .pt(px(10.))
                .border_t_1()
                .border_color(p.line)
                .text_size(px(13.))
                .child(line(
                    "Wanted",
                    format!(
                        "{} / {}",
                        human_bytes(row.total_wanted_done),
                        human_bytes(row.total_wanted)
                    ),
                ))
                .child(
                    line("Share ratio", ratio_label)
                        .id("torrent-details-seeding")
                        .test_support()
                        .cursor_pointer()
                        .hover(move |s| s.text_color(fg2))
                        .on_click(on_click_open(cx, move |shell, window, cx| {
                            open_seeding_limits_dialog(shell, Some(id), window, cx);
                        })),
                )
                .child(line("Uploaded", human_bytes(row.all_time_upload)))
                .child(line("Downloaded", human_bytes(row.all_time_download)))
                .child(line(
                    "Seeds / Peers",
                    format!(
                        "{} ({}) / {} ({})",
                        row.num_seeds, row.list_seeds, row.num_peers, row.list_peers
                    ),
                ))
                .when(row.active_duration_secs > 0, |s| {
                    s.child(line(
                        "Time active",
                        human_duration_secs(row.active_duration_secs),
                    ))
                })
                .when(row.finished_duration_secs > 0, |s| {
                    s.child(line(
                        "Time seeding",
                        human_duration_secs(row.finished_duration_secs),
                    ))
                })
                .child(
                    line("Save folder", short_dir(&row.save_dir))
                        .id("torrent-details-folder")
                        .test_support()
                        .cursor_pointer()
                        .hover(move |s| s.text_color(fg2))
                        .on_click(on_click_open(cx, move |shell, window, cx| {
                            open_change_torrent_folder_dialog(
                                shell,
                                row_move_fact.clone(),
                                window,
                                cx,
                            );
                        })),
                )
                .when(
                    row.has_metadata && row.state != TorrentState::Deleting,
                    |s| {
                        s.child(
                            line("Speed limit", cap_label)
                                .id("torrent-details-speed-limit")
                                .test_support()
                                .cursor_pointer()
                                .hover(move |s| s.text_color(fg2))
                                .on_click(on_click_open(cx, move |shell, window, cx| {
                                    open_torrent_speed_limit_dialog(shell, Some(id), window, cx);
                                })),
                        )
                    },
                )
                .child(line(
                    "Privacy",
                    if row.is_private {
                        "Private (DHT/PEX/LSD off)".into()
                    } else {
                        "Public".into()
                    },
                ))
                .children(
                    row.infohash_v1
                        .clone()
                        .map(|h| hash_row("Infohash v1", "copy-hash-v1", h)),
                )
                .children(
                    row.infohash_v2
                        .clone()
                        .map(|h| hash_row("Infohash v2", "copy-hash-v2", h)),
                )
                .children(
                    details
                        .filter(|d| !d.created_by.is_empty())
                        .map(|d| line("Created by", d.created_by.clone())),
                )
                .children(
                    details
                        .filter(|d| !d.comment.is_empty())
                        .map(|d| line("Comment", d.comment.clone())),
                ),
        )
}

fn render_files(
    row: &TorrentSnapshot,
    details: Option<&TorrentDetails>,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> Div {
    let id = row.id;
    let Some(files) = details
        .map(|d| d.files.as_slice())
        .filter(|f| !f.is_empty())
    else {
        return div()
            .py(px(24.))
            .text_center()
            .text_size(px(13.))
            .text_color(p.fg2)
            .child(if row.has_metadata {
                "Loading file list..."
            } else {
                "Waiting for torrent metadata"
            });
    };

    let all_indices: Vec<i32> = files.iter().map(|f| f.index).collect();
    let all_normal: Vec<(i32, u8)> = all_indices
        .iter()
        .map(|&i| (i, file_priority::NORMAL))
        .collect();
    let all_skip: Vec<(i32, u8)> = all_indices
        .iter()
        .map(|&i| (i, file_priority::SKIP))
        .collect();

    v_flex()
        .gap(px(10.))
        .child(
            h_flex()
                .justify_between()
                .text_size(px(12.))
                .text_color(p.fg2)
                .child(format!("{} file(s)", files.len()))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            Button::new("torrent-files-all")
                                .ghost()
                                .small()
                                .label("All")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.torrent_set_file_priorities(id, all_normal.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new("torrent-files-none")
                                .ghost()
                                .small()
                                .label("Skip all")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.torrent_set_file_priorities(id, all_skip.clone(), cx);
                                })),
                        ),
                ),
        )
        .children(files.iter().map(|f| render_file_item(id, f, p, cx)))
}

fn render_file_item(
    torrent_id: ndownloader_torrent::store::TorrentId,
    f: &TorrentFileSnapshot,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> Div {
    let idx = f.index;
    let wanted = f.priority != file_priority::SKIP;
    let frac =
        progress_fraction(f.done, Some(f.size)).unwrap_or(if f.size == 0 { 1.0 } else { 0.0 });
    let prios: [(&str, &str, u8); 4] = [
        ("skip", "Skip", file_priority::SKIP),
        ("normal", "Normal", file_priority::NORMAL),
        ("high", "High", file_priority::HIGH),
        ("max", "Max", file_priority::MAX),
    ];

    v_flex()
        .p(px(10.))
        .gap(px(6.))
        .rounded(px(8.))
        .bg(p.bg)
        .border_1()
        .border_color(p.line)
        .child(
            h_flex()
                .gap(px(8.))
                .child(
                    Checkbox::new(SharedString::from(format!("torrent-file-check-{idx}")))
                        .checked(wanted)
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            let prio = if *on {
                                file_priority::NORMAL
                            } else {
                                file_priority::SKIP
                            };
                            this.torrent_set_file_priorities(torrent_id, vec![(idx, prio)], cx);
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .text_color(if wanted { p.fg } else { p.fg3 })
                        .child(f.relative_path.clone()),
                ),
        )
        .child(
            h_flex()
                .gap(px(8.))
                .text_size(px(11.))
                .text_color(p.fg3)
                .child(
                    div().flex_1().h(px(4.)).rounded(px(2.)).bg(p.cell).child(
                        div()
                            .h_full()
                            .rounded(px(2.))
                            .w(relative(frac as f32))
                            .bg(if wanted { p.accent } else { p.fg3 }),
                    ),
                )
                .child(format!("{} / {}", human_bytes(f.done), human_bytes(f.size))),
        )
        .child(
            h_flex()
                .gap(px(4.))
                .children(prios.into_iter().map(|(slug, label, prio)| {
                    let active = f.priority == prio;
                    let btn_id = format!("torrent-file-prio-{idx}-{slug}");
                    segment(btn_id, active, p)
                        .flex_1()
                        .h(px(22.))
                        .px(px(4.))
                        .text_size(px(11.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.torrent_set_file_priorities(torrent_id, vec![(idx, prio)], cx);
                        }))
                        .child(label)
                })),
        )
}

fn render_trackers(
    shell: &AppShell,
    row: &TorrentSnapshot,
    details: Option<&TorrentDetails>,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> Div {
    let id = row.id;
    let trackers = details.map(|d| d.trackers.as_slice()).unwrap_or(&[]);

    v_flex()
        .gap(px(12.))
        .child(
            h_flex()
                .gap(px(6.))
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(shell.tracker_input())
                            .id("torrent-tracker-input")
                            .min_h(px(34.)),
                    ),
                )
                .child(
                    Button::new("torrent-tracker-add")
                        .outline()
                        .h(px(34.))
                        .label("Add")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.submit_add_tracker(id, window, cx);
                        })),
                ),
        )
        .when(trackers.is_empty(), |s| {
            s.child(
                div()
                    .py(px(18.))
                    .text_center()
                    .text_size(px(13.))
                    .text_color(p.fg2)
                    .child("No trackers"),
            )
        })
        .children(trackers.iter().enumerate().map(|(i, tr)| {
            let url = tr.url.clone();
            let failed = tr.fails > 0 && !tr.working && !tr.updating;
            let status_text = if tr.updating {
                "Updating...".into()
            } else if tr.working {
                "Working".into()
            } else if !tr.message.is_empty() {
                tr.message.clone()
            } else if failed {
                format!("Failed ({}x)", tr.fails)
            } else {
                "Idle".into()
            };
            let status_color = if failed { p.bad } else { p.fg2 };
            let counts = match (tr.seeds >= 0, tr.peers >= 0) {
                (true, true) => format!("{} seeds, {} peers", tr.seeds, tr.peers),
                _ => "No scrape data".into(),
            };
            let next = (tr.next_announce_secs > 0)
                .then(|| format!("Next {}", human_duration_secs(tr.next_announce_secs as u64)));

            v_flex()
                .p(px(10.))
                .gap(px(4.))
                .rounded(px(8.))
                .bg(p.bg)
                .border_1()
                .border_color(p.line)
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(tr.url.clone()),
                        )
                        .child(
                            Button::new(SharedString::from(format!("torrent-tracker-remove-{i}")))
                                .ghost()
                                .small()
                                .icon(icon(IconName::Trash, p.fg3).size(px(13.)))
                                .tooltip("Remove tracker")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.torrent_remove_tracker(id, url.clone(), cx);
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .gap(px(6.))
                        .text_size(px(12.))
                        .text_color(status_color)
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap(px(5.))
                                .when(failed, |s| {
                                    s.child(icon(IconName::TriangleAlert, p.bad).size(px(12.)))
                                })
                                .child(div().min_w_0().truncate().child(status_text)),
                        )
                        .children(next.map(|n| div().flex_shrink_0().text_color(p.fg3).child(n))),
                )
                .child(div().text_size(px(11.)).text_color(p.fg3).child(counts))
        }))
}

fn render_peers(details: Option<&TorrentDetails>, p: &Palette) -> Div {
    let peers = details.map(|d| d.peers.as_slice()).unwrap_or(&[]);
    if peers.is_empty() {
        return div()
            .py(px(24.))
            .text_center()
            .text_size(px(13.))
            .text_color(p.fg2)
            .child("No connected peers");
    }

    v_flex().gap(px(8.)).children(peers.iter().map(|peer| {
        let pct = format!("{}%", format_percent(peer.progress as f64));
        let client = if peer.client.is_empty() {
            "Unknown client"
        } else {
            &peer.client
        };
        v_flex()
            .p(px(10.))
            .gap(px(4.))
            .rounded(px(8.))
            .bg(p.bg)
            .border_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(peer.endpoint.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.))
                            .text_color(p.fg2)
                            .child(pct),
                    ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .text_size(px(11.))
                    .text_color(p.fg3)
                    .child(div().min_w_0().truncate().child(client.to_string()))
                    .child(format_peer_flags(peer.flags)),
            )
            .child(
                h_flex()
                    .justify_between()
                    .text_size(px(11.))
                    .text_color(p.fg2)
                    .child(format!("↓ {}", human_rate(peer.down_speed.max(0) as f64)))
                    .child(format!("↑ {}", human_rate(peer.up_speed.max(0) as f64))),
            )
    }))
}

fn render_actions(
    row: &TorrentSnapshot,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> impl IntoElement {
    let id = row.id;
    let show_resume = row.stop_reason.is_stopped()
        || matches!(
            row.state,
            TorrentState::MissingFiles | TorrentState::Errored
        );
    let is_deleting = row.state == TorrentState::Deleting;
    let (primary_icon, primary_label) = if row.stop_reason == StopReason::SeedingLimit {
        (IconName::Play, "Keep seeding")
    } else if show_resume {
        (IconName::Play, "Resume")
    } else {
        (IconName::Pause, "Pause")
    };
    let row_rem = row.clone();

    h_flex()
        .flex_shrink_0()
        .px(px(20.))
        .py(px(16.))
        .gap(px(8.))
        .border_t_1()
        .border_color(p.line)
        .when(!is_deleting, |s| {
            s.child(
                Button::new("torrent-action-pause-resume")
                    .outline()
                    .flex_1()
                    .h(px(34.))
                    .icon(icon(primary_icon, p.fg2))
                    .label(primary_label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if show_resume {
                            this.torrent_resume(id, cx);
                        } else {
                            this.torrent_pause(id, cx);
                        }
                    })),
            )
        })
        .child(
            Button::new("torrent-action-open-folder")
                .outline()
                .h(px(34.))
                .disabled(!row.ready_to_open)
                .icon(icon(IconName::FolderOpen, p.fg2))
                .tooltip(if row.ready_to_open {
                    "Open save folder"
                } else {
                    "Available once download finishes flushing to disk"
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_torrent_folder(id, cx);
                })),
        )
        .child(
            Button::new("torrent-action-remove")
                .outline()
                .h(px(34.))
                .disabled(row.deleting_in_flight)
                .icon(icon(IconName::Trash, p.fg2))
                .tooltip("Remove torrent")
                .on_click(on_click_open(cx, move |shell, window, cx| {
                    open_remove_torrent_dialog(shell, row_rem.clone(), window, cx);
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_torrent_pieces_handles_empty_skipped_and_large_counts() {
        assert!(fold_torrent_pieces(&[]).is_empty());
        assert_eq!(
            fold_torrent_pieces(&[1, 0, 1, 1]),
            [true, false, true, true]
        );
        let big = vec![1u8; MAX_CELLS * 4];
        assert_eq!(fold_torrent_pieces(&big).len(), MAX_CELLS);
        // Partial / skipped-file seeds must show real piece states, not force 100% lit.
        assert_eq!(fold_torrent_pieces(&[1, 0, 0]), [true, false, false]);
    }

    #[test]
    fn format_peer_flags_matches_libtorrent_bit_positions() {
        assert_eq!(format_peer_flags(0), "-");
        assert_eq!(
            format_peer_flags((1 << 0) | (1 << 10) | (1 << 17) | (1 << 19)),
            "I S uTP E"
        );
    }
}
