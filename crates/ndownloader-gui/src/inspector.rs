//! Details panel for the selected download: its piece map, connections, and facts.

use crate::app::{AppShell, on_click_open};
use crate::dialogs::{open_cancel_dialog, open_remove_dialog, open_speed_limit_dialog};
use crate::format::{
    display_name, human_bytes, human_duration_secs, human_eta, human_rate, is_connecting,
    progress_fraction, retry_text, share_fraction, short_dir, status_text, url_host,
};
use crate::ui::{Palette, icon, piece_grid};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px, relative,
};
use ndownloader_core::{DownloadSnapshot, DownloadState};
use std::collections::HashSet;

const MAP_COLS: usize = 24;
const MAX_CELLS: usize = MAP_COLS * 14;
const MIB: f64 = 1024. * 1024.;

/// What one square of the piece map stands for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Piece {
    Waiting,
    Arriving,
    Saved,
}

/// Maps the chunks of a download onto at most `MAX_CELLS` squares.
fn piece_map(chunk_count: u32, completed: &[u32], arriving: &[u32], is_done: bool) -> Vec<Piece> {
    let total = chunk_count as usize;
    let cells = total.min(MAX_CELLS);
    if is_done {
        return vec![Piece::Saved; cells];
    }

    let saved: HashSet<u32> = completed.iter().copied().collect();
    (0..cells)
        .map(|cell| {
            let chunks = (cell * total / cells) as u32..((cell + 1) * total / cells) as u32;
            if chunks.clone().all(|idx| saved.contains(&idx)) {
                Piece::Saved
            } else if arriving.iter().any(|idx| chunks.contains(idx)) {
                Piece::Arriving
            } else {
                Piece::Waiting
            }
        })
        .collect()
}

pub fn render_details(
    shell: &AppShell,
    row: &DownloadSnapshot,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> Div {
    let live =
        row.state == DownloadState::Running && !is_connecting(row) && row.progress.retry.is_none();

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
                .pb(px(6.))
                .pl(px(24.))
                .pr(px(16.))
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(15.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(display_name(row)),
                )
                .child(
                    Button::new("close-inspector")
                        .ghost()
                        .icon(icon(IconName::X, p.fg2))
                        .tooltip("Close details")
                        .on_click(cx.listener(|this, _, _, cx| this.close_details(cx))),
                ),
        )
        .child(
            v_flex()
                .id("details-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(24.))
                .pb(px(16.))
                .child(headline(shell, row, live, p))
                .children(render_map(row, live, p))
                .when(live, |s| {
                    let arriving = &row.progress.arriving_chunks;
                    let speeds: Vec<f64> = std::iter::zip(shell.worker_speeds_of(row.id), arriving)
                        .filter(|(_, chunk)| chunk.is_some())
                        .map(|(&speed, _)| speed)
                        .collect();
                    s.children(connections(&speeds, p))
                })
                .child(facts(row, p, cx)),
        )
        .child(actions(row, p, cx))
}

/// Big percentage with the rate beside it, or the state where there is none.
fn headline(shell: &AppShell, row: &DownloadSnapshot, live: bool, p: &Palette) -> Div {
    let fraction = if row.state == DownloadState::Done {
        Some(1.0)
    } else {
        progress_fraction(row.progress.done, row.progress.total)
    };
    let speed = if live { shell.speed_of(row.id) } else { 0.0 };
    let eta_speed = if live {
        shell.eta_speed_of(row.id)
    } else {
        0.0
    };
    let left = row
        .progress
        .total
        .and_then(|total| human_eta(total.checked_sub(row.progress.done)?, eta_speed));
    let failed = matches!(row.state, DownloadState::Failed { .. });
    let retry = retry_text(row);

    v_flex()
        .pt(px(12.))
        .pb(px(20.))
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_end()
                .justify_between()
                .children(fraction.map(|f| {
                    div()
                        .flex()
                        .items_baseline()
                        .child(
                            div()
                                .text_size(px(44.))
                                .line_height(px(48.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(format!("{:.0}", (f * 100.).floor())),
                        )
                        .child(div().text_size(px(22.)).text_color(p.fg2).child("%"))
                }))
                .child(
                    v_flex()
                        .items_end()
                        .pb(px(4.))
                        .when(live, |s| s.child(human_rate(speed)))
                        .when(!live && !failed, |s| {
                            s.child(if retry.is_some() {
                                "Waiting"
                            } else if is_connecting(row) {
                                "Connecting"
                            } else {
                                row.state.label()
                            })
                        })
                        .children(left.filter(|_| live).map(|left| {
                            div()
                                .text_size(px(13.))
                                .text_color(p.fg2)
                                .child(format!("{left} left"))
                        })),
                ),
        )
        .children(retry.map(|text| div().text_size(px(13.)).text_color(p.fg2).child(text)))
        .when(failed, |s| {
            s.child(
                div()
                    .flex()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .text_color(p.bad)
                    .child(icon(IconName::TriangleAlert, p.bad).mt(px(2.)))
                    .child(div().flex_1().min_w_0().child(status_text(row))),
            )
        })
}

fn render_map(row: &DownloadSnapshot, live: bool, p: &Palette) -> Option<Div> {
    let progress = &row.progress;
    let note = |text| Some(div().text_size(px(13.)).text_color(p.fg2).child(text));
    match &row.target {
        None => return None,
        Some(target) if !target.resumable => {
            return note(
                "This server sends the file in one piece, so it can't be paused or split up.",
            );
        }
        Some(_) if progress.chunk_count == 0 => return None,
        Some(_) => {}
    }

    let arriving: Vec<u32> = progress.arriving_chunks.iter().flatten().copied().collect();
    let is_done = row.state == DownloadState::Done;
    let saved = if live { p.accent } else { p.fg3 };
    let saved = if is_done { p.accent } else { saved };
    let colors = piece_map(
        progress.chunk_count,
        &progress.completed_chunks,
        &arriving,
        is_done,
    )
    .into_iter()
    .map(|piece| match piece {
        Piece::Saved => saved,
        Piece::Arriving => p.head,
        Piece::Waiting => p.cell,
    })
    .collect();
    let legend = |color, text: &'static str| {
        h_flex()
            .gap(px(6.))
            .child(div().size(px(8.)).bg(color))
            .child(text)
    };

    Some(
        v_flex()
            .gap(px(14.))
            .child(piece_grid(colors, MAP_COLS, 12., 2.))
            .when(!is_done, |s| {
                s.child(
                    h_flex()
                        .gap(px(16.))
                        .text_size(px(12.))
                        .text_color(p.fg2)
                        .child(legend(saved, "Saved"))
                        .when(live, |s| s.child(legend(p.head, "Arriving")))
                        .child(legend(p.cell, "Waiting")),
                )
            }),
    )
}

/// Speed of each connection; bars are relative to the fastest one.
fn connections(speeds: &[f64], p: &Palette) -> Option<Div> {
    let fastest = speeds.iter().copied().fold(0.0, f64::max);
    if fastest <= 0.0 {
        return None;
    }
    let (unit, unit_name) = if fastest >= MIB {
        (MIB, "MiB/s each")
    } else {
        (1024., "KiB/s each")
    };
    let cell = |n: usize, speed: f64| {
        h_flex()
            .flex_1()
            .gap(px(8.))
            .child(
                div()
                    .w(px(16.))
                    .text_color(p.fg3)
                    .child((n + 1).to_string()),
            )
            .child(
                div().flex_1().h(px(4.)).bg(p.cell).child(
                    div()
                        .h_full()
                        .w(relative(share_fraction(speed as u64, fastest as u64) as f32))
                        .bg(p.fg3),
                ),
            )
            .child(
                div()
                    .w(px(34.))
                    .text_right()
                    .text_color(p.fg2)
                    .child(format!("{:.1}", speed / unit)),
            )
    };

    Some(
        v_flex()
            .pt(px(24.))
            .gap(px(6.))
            .text_size(px(12.))
            .child(
                h_flex()
                    .justify_between()
                    .pb(px(4.))
                    .text_size(px(13.))
                    .text_color(p.fg3)
                    .child(match speeds.len() {
                        1 => "1 connection".to_string(),
                        n => format!("{n} connections"),
                    })
                    .child(unit_name),
            )
            .children(speeds.chunks(2).enumerate().map(|(pair, speeds)| {
                h_flex()
                    .gap(px(18.))
                    .children(
                        speeds
                            .iter()
                            .enumerate()
                            .map(|(i, &speed)| cell(pair * 2 + i, speed)),
                    )
                    .when(speeds.len() == 1, |s| s.child(div().flex_1()))
            })),
    )
}

fn facts(row: &DownloadSnapshot, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let line = |label: &'static str, value: String| {
        h_flex()
            .h(px(26.))
            .gap(px(16.))
            .justify_between()
            .child(div().flex_shrink_0().text_color(p.fg3).child(label))
            .child(div().min_w_0().truncate().child(value))
    };
    let size = row.progress.total.filter(|&t| t > 0).map(human_bytes);
    let folder = row.output_path.as_deref().and_then(|path| path.parent());
    let active = (row.active_ms >= 1000).then(|| human_duration_secs(row.active_ms / 1000));
    let limit = if row.speed_limit_bps > 0 {
        human_rate(row.speed_limit_bps as f64)
    } else {
        "None".to_string()
    };
    let id = row.id;
    let fg2 = p.fg2;

    v_flex()
        .mt(px(20.))
        .pt(px(12.))
        .border_t_1()
        .border_color(p.line)
        .text_size(px(13.))
        .child(line("Size", size.unwrap_or_else(|| "Unknown".into())))
        .child(line("From", url_host(&row.request.url).to_string()))
        .children(folder.map(|dir| line("Folder", short_dir(dir))))
        .children(active.map(|time| line("Time active", time)))
        .when(!row.state.is_terminal(), |s| {
            s.child(
                line("Speed limit", limit)
                    .id("details-speed-limit")
                    .test_support()
                    .cursor_pointer()
                    .hover(move |s| s.text_color(fg2))
                    .on_click(on_click_open(cx, move |shell, window, cx| {
                        open_speed_limit_dialog(shell, Some(id), window, cx);
                    })),
            )
        })
}

fn actions(row: &DownloadSnapshot, p: &Palette, cx: &mut Context<AppShell>) -> impl IntoElement {
    let id = row.id;
    let button = |id: &'static str, name, label: &'static str| {
        Button::new(id)
            .outline()
            .flex_1()
            .h(px(34.))
            .icon(icon(name, p.fg2))
            .label(label)
    };
    let first = match row.state {
        DownloadState::Done => button("action-show", IconName::FolderOpen, "Show in folder")
            .on_click(cx.listener(move |this, _, _, cx| this.show_in_folder(id, cx))),
        DownloadState::Failed { .. } | DownloadState::Canceled => {
            button("action-retry", IconName::RotateCw, "Try again")
                .on_click(cx.listener(move |this, _, _, cx| this.retry(id, cx)))
        }
        DownloadState::Paused => button("action-pause-resume", IconName::Play, "Resume")
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_pause(id, cx))),
        _ => button("action-pause-resume", IconName::Pause, "Pause")
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_pause(id, cx))),
    };
    let row = row.clone();
    let second = if row.state.is_terminal() {
        button("action-remove", IconName::Trash, "Remove")
            .on_click(on_click_open(cx, move |shell, window, cx| {
                open_remove_dialog(shell, row.clone(), window, cx)
            }))
    } else {
        button("action-cancel", IconName::X, "Cancel")
            .on_click(on_click_open(cx, move |shell, window, cx| {
                open_cancel_dialog(shell, row.clone(), window, cx)
            }))
    };

    h_flex()
        .flex_shrink_0()
        .px(px(24.))
        .py(px(20.))
        .gap(px(8.))
        .child(first)
        .child(second)
}

#[cfg(test)]
mod tests {
    use super::{MAX_CELLS, Piece, piece_map};

    #[test]
    fn piece_map_marks_saved_arriving_and_waiting_chunks() {
        use Piece::{Arriving, Saved, Waiting};
        assert!(piece_map(0, &[], &[], false).is_empty());
        assert_eq!(
            piece_map(6, &[0, 3], &[1, 4], false),
            [Saved, Arriving, Waiting, Saved, Arriving, Waiting]
        );
    }

    #[test]
    fn piece_map_folds_big_files_into_a_fixed_number_of_squares() {
        let chunks = MAX_CELLS as u32 * 2;
        // Two chunks per square: the first is complete, the second only half.
        let map = piece_map(chunks, &[0, 1, 2], &[3], false);
        assert_eq!(map.len(), MAX_CELLS);
        assert_eq!(map[..3], [Piece::Saved, Piece::Arriving, Piece::Waiting]);

        // A finished download is all saved, even after its chunk list is cleared.
        assert!(
            piece_map(chunks, &[], &[], true)
                .iter()
                .all(|&piece| piece == Piece::Saved)
        );
    }
}
