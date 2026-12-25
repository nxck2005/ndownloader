//! LinkGrabber tab UI: collapsible packages, item selection, filters, and bulk controls.

use crate::app::AppShell;
use crate::dialogs::{open_edit_package_dialog, open_paste_grab_dialog};
use crate::format::human_bytes;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex, v_flex,
};
use gpui_kit::{
    Context, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px,
};
use ndownloader_core::Category;
use ndownloader_core::grabber::{GrabItem, GrabPackage, GrabStatus};

pub fn render_grabber_action_bar(shell: &AppShell, cx: &mut Context<AppShell>) -> impl IntoElement {
    let theme = cx.theme();
    let watch_on = shell.settings().clipboard_monitor;
    let selected_n = shell.grabber_visible_selected_count();
    let total_n = shell.grabber_total_count();
    let active_cat = shell.grab_category_filter();

    let mut cat_pills = h_flex().gap_1().items_center();
    let all_active = active_cat.is_none();
    let mut all_btn = Button::new("grab-filter-all").xsmall().label("All");
    all_btn = if all_active {
        all_btn.primary()
    } else {
        all_btn.ghost()
    };
    cat_pills = cat_pills.child(all_btn.on_click(cx.listener(|this, _, _, cx| {
        this.set_grab_category_filter(None, cx);
    })));

    for cat in [
        Category::Video,
        Category::Audio,
        Category::Archives,
        Category::Programs,
        Category::Documents,
    ] {
        let is_on = active_cat == Some(cat);
        let btn_id = format!("grab-filter-{}", cat.as_db_str());
        let mut btn = Button::new(ElementId::Name(btn_id.into()))
            .xsmall()
            .label(cat.label());
        btn = if is_on { btn.primary() } else { btn.ghost() };
        cat_pills = cat_pills.child(btn.on_click(cx.listener(move |this, _, _, cx| {
            this.set_grab_category_filter(Some(cat), cx);
        })));
    }

    let mut watch_btn = Button::new("grab-clipboard-toggle")
        .xsmall()
        .label(if watch_on {
            "Clipboard: On"
        } else {
            "Clipboard: Off"
        });
    watch_btn = if watch_on {
        watch_btn.primary()
    } else {
        watch_btn.ghost()
    };

    v_flex()
        .w_full()
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.sidebar)
        .child(
            h_flex()
                .h(px(36.))
                .w_full()
                .px_4()
                .gap_2()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Button::new("grab-paste-btn")
                                .ghost()
                                .xsmall()
                                .label("Paste URLs")
                                .on_click(cx.listener(|_, _, window, cx| {
                                    let shell = cx.entity();
                                    open_paste_grab_dialog(shell, window, cx);
                                })),
                        )
                        .child(watch_btn.on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_clipboard_monitor(cx);
                        })))
                        .child(
                            Button::new("grab-clean-btn")
                                .ghost()
                                .xsmall()
                                .label("Clean Offline/Dups")
                                .disabled(total_n == 0)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clean_grabber(cx);
                                })),
                        )
                        .child(
                            Button::new("grab-clear-btn")
                                .ghost()
                                .xsmall()
                                .label("Clear")
                                .disabled(total_n == 0)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_grabber(cx);
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new("grab-start-paused")
                                .ghost()
                                .xsmall()
                                .label("Add Paused")
                                .disabled(selected_n == 0)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.start_grabbed_downloads(true, cx);
                                })),
                        )
                        .child(
                            Button::new("grab-start-selected")
                                .primary()
                                .xsmall()
                                .label(format!("Start Selected ({selected_n})"))
                                .disabled(selected_n == 0)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.start_grabbed_downloads(false, cx);
                                })),
                        ),
                ),
        )
        .child(
            h_flex()
                .h(px(30.))
                .w_full()
                .px_4()
                .border_t_1()
                .border_color(theme.border)
                .items_center()
                .justify_between()
                .child(cat_pills)
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{total_n} grabbed")),
                ),
        )
}

pub fn render_grabber_body(shell: &AppShell, cx: &mut Context<AppShell>) -> impl IntoElement {
    let theme = cx.theme();
    let muted_fg = theme.muted_foreground;
    let packages = shell.grab_packages();
    let query = shell.search_query();
    let cat_filter = shell.grab_category_filter();

    if packages.is_empty() {
        return v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .p_6()
            .gap_2()
            .child(
                div()
                    .text_base()
                    .font_medium()
                    .child("LinkGrabber is empty"),
            )
            .child(
                div().text_sm().text_color(muted_fg).child(
                    "Click Paste URLs or turn on Clipboard Watch to collect and probe links.",
                ),
            )
            .into_any_element();
    }

    let mut list = v_flex()
        .id("grabber-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .p_3()
        .gap_2p5();

    for pkg in packages {
        let filtered_items: Vec<&GrabItem> = pkg
            .items
            .iter()
            .filter(|item| matches_grab_filter(item, query, cat_filter))
            .collect();
        if filtered_items.is_empty() {
            continue;
        }
        list = list.child(render_package_card(pkg, &filtered_items, cx));
    }

    list.into_any_element()
}

pub(crate) fn matches_grab_filter(
    item: &GrabItem,
    query: &str,
    cat_filter: Option<Category>,
) -> bool {
    if let Some(cat) = cat_filter
        && item.category != cat
    {
        return false;
    }
    if !query.is_empty() {
        let name = item.filename.to_ascii_lowercase();
        let url = item.request.url.to_ascii_lowercase();
        if !name.contains(query) && !url.contains(query) {
            return false;
        }
    }
    true
}

fn render_package_card(
    pkg: &GrabPackage,
    items: &[&GrabItem],
    cx: &mut Context<AppShell>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let border = theme.border;
    let header_bg = theme.muted;
    let card_bg = theme.background;
    let fg = theme.foreground;
    let muted_fg = theme.muted_foreground;
    let danger = theme.danger;

    let pkg_id = pkg.id;
    let pkg_name = pkg.name.clone();
    let pkg_dir_str = pkg.dir.to_string_lossy().to_string();
    let all_selected = !pkg.items.is_empty() && pkg.items.iter().all(|i| i.selected);
    let chevron = if pkg.collapsed { "▸" } else { "▾" };
    let known_size = pkg.total_known_size();
    let meta_summary = if known_size > 0 {
        format!("{} items · {}", pkg.items.len(), human_bytes(known_size))
    } else {
        format!("{} items", pkg.items.len())
    };

    let edit_name = pkg_name.clone();
    let edit_dir = pkg_dir_str.clone();

    let mut card = v_flex()
        .w_full()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(card_bg)
        .overflow_hidden()
        .child(
            h_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_2()
                .items_center()
                .justify_between()
                .bg(header_bg)
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .id(ElementId::Name(
                                    format!("grab-toggle-pkg-{}", pkg_id.0).into(),
                                ))
                                .test_support()
                                .cursor_pointer()
                                .text_xs()
                                .text_color(muted_fg)
                                .child(chevron)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_grab_package_collapsed(pkg_id, cx);
                                })),
                        )
                        .child(
                            Checkbox::new(ElementId::Name(
                                format!("grab-chk-pkg-{}", pkg_id.0).into(),
                            ))
                            .checked(all_selected)
                            .on_click(cx.listener(
                                move |this, checked, _, cx| {
                                    this.set_grab_package_selected(pkg_id, *checked, cx);
                                },
                            )),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(fg)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(pkg_name),
                        )
                        .child(div().text_xs().text_color(muted_fg).child(meta_summary))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(format!("→ {pkg_dir_str}")),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Button::new(ElementId::Name(
                                format!("grab-edit-pkg-{}", pkg_id.0).into(),
                            ))
                            .ghost()
                            .xsmall()
                            .label("Edit")
                            .on_click(cx.listener(
                                move |_, _, window, cx| {
                                    let shell = cx.entity();
                                    open_edit_package_dialog(
                                        shell,
                                        pkg_id,
                                        edit_name.clone(),
                                        edit_dir.clone(),
                                        window,
                                        cx,
                                    );
                                },
                            )),
                        )
                        .child(
                            Button::new(ElementId::Name(
                                format!("grab-rm-pkg-{}", pkg_id.0).into(),
                            ))
                            .ghost()
                            .xsmall()
                            .label("Remove")
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.remove_grab_package(pkg_id, cx);
                                },
                            )),
                        ),
                ),
        );

    if !pkg.collapsed {
        for item in items {
            let item_id = item.id;
            let status_text = match &item.status {
                GrabStatus::Offline { message } => format!("Offline: {message}"),
                other => other.label().to_string(),
            };
            let is_offline = matches!(item.status, GrabStatus::Offline { .. });
            let status_color = if is_offline { danger } else { muted_fg };
            let size_text = item
                .size
                .map(human_bytes)
                .unwrap_or_else(|| "—".to_string());
            let dup_text = item.duplicate.label().unwrap_or("");

            card = card.child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .pl_8()
                    .gap_3()
                    .items_center()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .child(
                        Checkbox::new(ElementId::Name(
                            format!("grab-item-chk-{}", item_id.0).into(),
                        ))
                        .checked(item.selected)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_grab_item_selected(item_id, cx);
                        })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(140.))
                            .text_color(fg)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(item.filename.clone()),
                    )
                    .child(
                        div()
                            .w(px(160.))
                            .text_color(status_color)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(status_text),
                    )
                    .child(
                        div()
                            .w(px(72.))
                            .text_color(if dup_text.is_empty() {
                                muted_fg
                            } else {
                                danger
                            })
                            .child(dup_text),
                    )
                    .child(div().w(px(82.)).text_color(muted_fg).child(size_text))
                    .child(
                        div()
                            .w(px(70.))
                            .text_color(muted_fg)
                            .child(item.category.label()),
                    )
                    .child(
                        Button::new(ElementId::Name(
                            format!("grab-rm-item-{}", item_id.0).into(),
                        ))
                        .ghost()
                        .xsmall()
                        .label("×")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_grab_item(item_id, cx);
                        })),
                    ),
            );
        }
    }

    card
}
