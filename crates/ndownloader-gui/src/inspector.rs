//! Collapsible bottom inspector showing an IDM-style chunk map, per-worker
//! share bars, URLs, output path, and error details for the selected download.

use crate::app::AppShell;
use crate::format::{
    busiest_worker, display_name, human_bytes, human_duration_ms, human_rate, share_fraction,
};
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::{Context, IntoElement, ParentElement as _, Styled as _, div, px};
use ndownloader_core::{DownloadSnapshot, DownloadState};
use std::collections::HashSet;

const MAX_SEGMENT_CELLS: usize = 64;
const MAX_VISIBLE_WORKERS: usize = 8;

/// Completion bucket for one visual cell in the segment map.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SegmentCell {
    Empty,
    Partial,
    Full,
}

/// Maps `chunk_count` chunks and `completed` indices into at most
/// `MAX_SEGMENT_CELLS` visual buckets so huge files stay fast to render.
pub fn segment_buckets(chunk_count: u32, completed: &[u32], is_done: bool) -> Vec<SegmentCell> {
    if chunk_count == 0 {
        return Vec::new();
    }
    let total = chunk_count as usize;
    let cells = total.min(MAX_SEGMENT_CELLS);
    if is_done {
        return vec![SegmentCell::Full; cells];
    }

    let done_set: HashSet<u32> = completed.iter().copied().collect();
    let mut out = Vec::with_capacity(cells);
    for cell in 0..cells {
        let lo = cell * total / cells;
        let hi = ((cell + 1) * total / cells).max(lo + 1).min(total);
        let span = hi - lo;
        let hits = (lo..hi)
            .filter(|&idx| done_set.contains(&(idx as u32)))
            .count();
        let state = if hits == 0 {
            SegmentCell::Empty
        } else if hits == span {
            SegmentCell::Full
        } else {
            SegmentCell::Partial
        };
        out.push(state);
    }
    out
}

pub fn render_inspector(
    row: &DownloadSnapshot,
    worker_speeds: &[f64],
    cx: &mut Context<AppShell>,
) -> impl IntoElement {
    let theme = cx.theme();
    let bg = theme.sidebar;
    let border = theme.border;
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let primary = theme.primary;
    let accent = theme.accent;
    let bar_bg = theme.muted;
    let danger = theme.danger;

    let name = display_name(row);
    let is_done = row.state == DownloadState::Done;
    let resumable = row.target.as_ref().is_some_and(|t| t.resumable);
    let mut subtitle_parts = vec![format!("#{}", row.id.0), row.state.label().to_string()];
    if let Some(target) = &row.target {
        if target.resumable {
            subtitle_parts.push(format!(
                "ranges ok · {} workers",
                row.progress.worker_bytes.len()
            ));
        } else {
            subtitle_parts.push("single stream".to_string());
        }
    }
    if row.progress.elapsed_ms > 0 {
        subtitle_parts.push(format!(
            "{} this attempt",
            human_duration_ms(row.progress.elapsed_ms)
        ));
    }
    if row.speed_limit_bps > 0 {
        subtitle_parts.push(format!("cap {}", human_rate(row.speed_limit_bps as f64)));
    }

    let resolved_differs = row
        .target
        .as_ref()
        .filter(|t| t.resolved_url != row.request.url)
        .map(|t| t.resolved_url.clone());
    let output_path = row
        .output_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    let err_msg = match &row.state {
        DownloadState::Failed { message } => Some(message.clone()),
        _ => None,
    };

    let mut panel = v_flex()
        .w_full()
        .max_h(px(300.))
        .overflow_hidden()
        .flex_shrink_0()
        .bg(bg)
        .border_t_1()
        .border_color(border)
        .px_4()
        .py_3()
        .gap_2()
        .text_color(fg)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().text_sm().font_semibold().child(name))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child(subtitle_parts.join(" · ")),
                        ),
                )
                .child(
                    Button::new("close-inspector")
                        .ghost()
                        .xsmall()
                        .label("Close")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_inspector(cx);
                        })),
                ),
        )
        .child(
            v_flex()
                .gap_0p5()
                .text_xs()
                .text_color(muted_fg)
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(format!("URL: {}", row.request.url)),
                )
                .children(resolved_differs.map(|u| {
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(format!("Resolved: {u}"))
                }))
                .children(output_path.map(|p| {
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(format!("Path: {p}"))
                }))
                .children(err_msg.map(|e| div().text_color(danger).child(format!("! Error: {e}")))),
        );

    if resumable && row.progress.chunk_count > 0 {
        let cells = segment_buckets(
            row.progress.chunk_count,
            &row.progress.completed_chunks,
            is_done,
        );
        let done_count = if is_done {
            row.progress.chunk_count
        } else {
            row.progress.completed_chunks.len() as u32
        };

        panel =
            panel.child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("Segments")
                            .child(format!(
                                "{done_count} / {} chunks completed",
                                row.progress.chunk_count
                            )),
                    )
                    .child(h_flex().h(px(10.)).w_full().gap(px(2.)).children(
                        cells.into_iter().map(move |cell| {
                            let color = match cell {
                                SegmentCell::Full => primary,
                                SegmentCell::Partial => accent,
                                SegmentCell::Empty => bar_bg,
                            };
                            div().flex_1().h_full().rounded_xs().bg(color)
                        }),
                    )),
            );

        let workers = &row.progress.worker_bytes;
        let busiest = busiest_worker(workers);
        let visible_n = workers.len().min(MAX_VISIBLE_WORKERS);
        let hidden_bytes: u64 = workers[visible_n..].iter().sum();
        let hidden_count = workers.len().saturating_sub(visible_n);

        let mut worker_rows = v_flex().gap_1().child(
            div()
                .text_xs()
                .text_color(muted_fg)
                .child("Worker share of this attempt (scaled to busiest worker — not completion)"),
        );

        // Two-column compact worker grid so up to 8 workers fit cleanly without scrolling.
        for pair in (0..visible_n).step_by(2) {
            let mut row_el = h_flex().gap_4().w_full();
            for w_idx in pair..(pair + 2).min(visible_n) {
                let bytes = workers[w_idx];
                let speed = worker_speeds.get(w_idx).copied().unwrap_or(0.0);
                let frac = share_fraction(bytes, busiest);
                let fill_w = (frac * 120.0).round() as f32;

                row_el = row_el.child(
                    h_flex()
                        .flex_1()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .child(
                            div()
                                .w(px(26.))
                                .text_color(muted_fg)
                                .child(format!("w{w_idx}")),
                        )
                        .child(
                            div()
                                .h(px(6.))
                                .w(px(120.))
                                .rounded_sm()
                                .bg(bar_bg)
                                .overflow_hidden()
                                .child(div().h_full().w(px(fill_w)).bg(primary)),
                        )
                        .child(div().w(px(68.)).text_color(fg).child(human_bytes(bytes)))
                        .child(div().text_color(muted_fg).child(human_rate(speed))),
                );
            }
            worker_rows = worker_rows.child(row_el);
        }

        if hidden_count > 0 {
            worker_rows = worker_rows.child(div().text_xs().text_color(muted_fg).child(format!(
                "+{hidden_count} more workers, {} combined",
                human_bytes(hidden_bytes)
            )));
        }
        panel = panel.child(worker_rows);
    } else if row.target.is_some() {
        panel = panel.child(div().text_xs().text_color(muted_fg).child(
            "Single stream — server does not support byte ranges (no segment map or per-worker breakdown).",
        ));
    } else {
        panel = panel.child(
            div()
                .text_xs()
                .text_color(muted_fg)
                .child("Waiting for initial probe to resolve size and range support."),
        );
    }

    panel
}

#[cfg(test)]
mod tests {
    use super::{MAX_SEGMENT_CELLS, SegmentCell, segment_buckets};

    #[test]
    fn segment_buckets_handles_exact_done_and_downsampled_chunk_counts() {
        assert!(segment_buckets(0, &[], false).is_empty());

        let small = segment_buckets(4, &[0, 2], false);
        assert_eq!(
            small,
            vec![
                SegmentCell::Full,
                SegmentCell::Empty,
                SegmentCell::Full,
                SegmentCell::Empty,
            ]
        );

        // 128 chunks downsample to 64 cells (2 chunks per cell).
        // Cell 0 has chunks 0 & 1 (both done -> Full); cell 1 has only chunk 2 (Partial).
        let large = segment_buckets(128, &[0, 1, 2], false);
        assert_eq!(large.len(), MAX_SEGMENT_CELLS);
        assert_eq!(large[0], SegmentCell::Full);
        assert_eq!(large[1], SegmentCell::Partial);
        assert_eq!(large[2], SegmentCell::Empty);

        // Done always marks every cell full even after completed_chunks is cleared.
        assert!(
            segment_buckets(128, &[], true)
                .iter()
                .all(|&c| c == SegmentCell::Full)
        );
    }
}
