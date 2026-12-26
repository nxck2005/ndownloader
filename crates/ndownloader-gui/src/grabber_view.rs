//! LinkGrabber page: packages of collected links, filters, and the start bar.

use crate::app::{AppShell, page_title};
use crate::dialogs::open_edit_package_dialog;
use crate::format::{count_of, human_bytes, short_dir};
use crate::ui::{Palette, category_icon, icon, segment};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use ndownloader_core::Category;
use ndownloader_core::grabber::{DuplicateStatus, GrabItem, GrabPackage, GrabStatus};

pub fn render_grabber(
    shell: &AppShell,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> impl IntoElement + use<> {
    let packages = shell.grab_packages();
    let page = v_flex().size_full();
    if packages.is_empty() {
        return page
            .items_center()
            .justify_center()
            .px(px(24.))
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(20.))
                    .line_height(px(28.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("No links yet"),
            )
            .child(
                div()
                    .max_w(px(420.))
                    .text_center()
                    .text_color(p.fg2)
                    .child("Paste links, or turn on Watch clipboard to collect every link you copy. Each one is checked before you download it."),
            );
    }

    let summary = format!(
        "{} in {}",
        count_of(shell.grabber_total_count(), "link"),
        count_of(packages.len(), "package")
    );
    let cards = packages.iter().filter_map(|pkg| {
        let items: Vec<&GrabItem> = pkg
            .items
            .iter()
            .filter(|item| {
                matches_grab_filter(item, shell.search_query(), shell.grab_category_filter())
            })
            .collect();
        (!items.is_empty()).then(|| render_package(pkg, &items, p, cx))
    });
    let cards: Vec<_> = cards.collect();
    let nothing_matches = cards.is_empty();

    page.child(
        h_flex()
            .flex_shrink_0()
            .h(px(60.))
            .px(px(24.))
            .pt(px(8.))
            .gap(px(12.))
            .child(page_title("LinkGrabber"))
            .child(div().text_color(p.fg2).child(summary)),
    )
    .child(render_filters(shell, p, cx))
    .child(
        v_flex()
            .id("grabber-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(24.))
            .pb(px(16.))
            .gap(px(12.))
            .children(cards)
            .when(nothing_matches, |s| {
                s.child(
                    div()
                        .pt(px(40.))
                        .text_center()
                        .text_color(p.fg2)
                        .child("Nothing matches"),
                )
            }),
    )
    .child(render_start_bar(shell, p, cx))
}

fn render_filters(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let active = shell.grab_category_filter();
    let items = || shell.grab_packages().iter().flat_map(|pkg| &pkg.items);
    let mut pills = vec![(SharedString::from("grab-filter-all"), "All", None)];
    for cat in Category::ALL {
        if active == Some(cat) || items().any(|i| i.category == cat) {
            let id = format!("grab-filter-{}", cat.as_db_str()).into();
            pills.push((id, cat.label(), Some(cat)));
        }
    }
    let any_offline = items().any(|i| matches!(i.status, GrabStatus::Offline { .. }));
    let any_duplicate = items().any(|i| i.duplicate != DuplicateStatus::None);
    let tidy = |id: &'static str,
                label: &'static str,
                enabled: bool,
                act: fn(&mut AppShell, &mut Context<AppShell>),
                cx: &mut Context<AppShell>| {
        Button::new(id)
            .ghost()
            .h(px(28.))
            .text_color(if enabled { p.fg2 } else { p.fg3.opacity(0.5) })
            .label(label)
            .disabled(!enabled)
            .on_click(cx.listener(move |this, _, _, cx| act(this, cx)))
    };

    h_flex()
        .flex_shrink_0()
        .px(px(14.))
        .pb(px(12.))
        .gap(px(2.))
        .children(pills.into_iter().map(|(id, label, cat)| {
            segment(id, active == cat, p)
                .on_click(cx.listener(move |this, _, _, cx| this.set_grab_category_filter(cat, cx)))
                .child(label)
        }))
        .child(div().flex_1())
        .child(tidy(
            "grab-remove-offline",
            "Remove offline",
            any_offline,
            AppShell::remove_offline_links,
            cx,
        ))
        .child(tidy(
            "grab-remove-duplicates",
            "Remove duplicates",
            any_duplicate,
            AppShell::remove_duplicate_links,
            cx,
        ))
        .child(tidy(
            "grab-clear-btn",
            "Clear all",
            true,
            AppShell::clear_grabber,
            cx,
        ))
}

fn render_start_bar(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let picked: Vec<_> = shell.grabber_selection().map(|item| item.size).collect();
    let bytes: u64 = picked.iter().flatten().sum();
    let unknown = picked.iter().filter(|size| size.is_none()).count();
    let mut sizes = Vec::new();
    if bytes > 0 {
        sizes.push(human_bytes(bytes));
    }
    if unknown > 0 {
        sizes.push(format!("{} still unknown", count_of(unknown, "size")));
    }

    h_flex()
        .flex_shrink_0()
        .h(px(64.))
        .px(px(24.))
        .gap(px(8.))
        .border_t_1()
        .border_color(p.line)
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .child(format!("{} selected", picked.len())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(p.fg2)
                .child(sizes.join(", ")),
        )
        .child(
            Button::new("grab-start-paused")
                .outline()
                .h(px(34.))
                .label("Add paused")
                .disabled(picked.is_empty())
                .on_click(cx.listener(|this, _, _, cx| this.start_grabbed_downloads(true, cx))),
        )
        .child(
            Button::new("grab-start-selected")
                .primary()
                .h(px(34.))
                .icon(icon(IconName::Download, p.bg))
                .label(format!("Start {}", count_of(picked.len(), "download")))
                .disabled(picked.is_empty())
                .on_click(cx.listener(|this, _, _, cx| this.start_grabbed_downloads(false, cx))),
        )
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

fn render_package(
    pkg: &GrabPackage,
    items: &[&GrabItem],
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> Div {
    let id = pkg.id;
    let element_id = |what: &str| SharedString::from(format!("grab-{what}-{}", id.0));
    let ticked = pkg.selected_count();
    let size = pkg.total_known_size();
    let mut meta = count_of(pkg.items.len(), "link");
    if size > 0 {
        meta = format!("{meta}, {}", human_bytes(size));
    }
    let (name, dir) = (pkg.name.clone(), short_dir(&pkg.dir));
    let shell = cx.entity();
    let edit = {
        let (name, dir, shell) = (name.clone(), dir.clone(), shell.clone());
        move |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            open_edit_package_dialog(shell.clone(), id, name.clone(), dir.clone(), window, cx);
        }
    };
    let edit_from_menu = edit.clone();

    let header = h_flex()
        .h(px(52.))
        .px(px(12.))
        .gap(px(12.))
        .child(
            Checkbox::new(element_id("chk-pkg"))
                .checked(ticked == pkg.items.len())
                .indeterminate(ticked > 0 && ticked < pkg.items.len())
                .on_click(cx.listener(move |this, checked, _, cx| {
                    this.set_grab_package_selected(id, *checked, cx);
                })),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .child(name),
        )
        .child(
            div()
                .flex_1()
                .flex_shrink_0()
                .text_size(px(13.))
                .text_color(p.fg2)
                .child(meta),
        )
        .child(
            Button::new(element_id("edit-pkg"))
                .ghost()
                .h(px(28.))
                .text_color(p.fg2)
                .icon(icon(IconName::FolderOpen, p.fg3))
                .label(dir)
                .tooltip("Change name or folder")
                .on_click(move |_, window, cx| edit(window, cx)),
        )
        .child(
            Button::new(element_id("menu-pkg"))
                .ghost()
                .icon(icon(IconName::Ellipsis, p.fg2))
                .dropdown_menu(move |menu, _, _| {
                    let (edit, shell) = (edit_from_menu.clone(), shell.clone());
                    menu.item(
                        PopupMenuItem::new("Change name or folder")
                            .on_click(move |_, window, cx| edit(window, cx)),
                    )
                    .item(
                        PopupMenuItem::new("Remove these links").on_click(move |_, _, cx| {
                            shell.update(cx, |s, cx| s.remove_grab_package(id, cx));
                        }),
                    )
                }),
        )
        .child(
            Button::new(element_id("toggle-pkg"))
                .ghost()
                .icon(icon(
                    if pkg.collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    },
                    p.fg2,
                ))
                .tooltip(if pkg.collapsed {
                    "Show links"
                } else {
                    "Hide links"
                })
                .on_click(
                    cx.listener(move |this, _, _, cx| this.toggle_grab_package_collapsed(id, cx)),
                ),
        );

    v_flex()
        .flex_shrink_0()
        .rounded(px(12.))
        .border_1()
        .border_color(p.line)
        .bg(p.card)
        .child(header)
        .when(!pkg.collapsed, |s| {
            s.children(items.iter().map(|item| render_item(item, p, cx)))
        })
}

fn render_item(item: &GrabItem, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let id = item.id;
    let offline = matches!(item.status, GrabStatus::Offline { .. });
    let (mark, status) = match (&item.status, item.duplicate) {
        (GrabStatus::Offline { message }, _) => {
            (IconName::TriangleAlert, format!("Offline, {message}"))
        }
        (_, DuplicateStatus::InQueue) => (IconName::Copy, "Already in downloads".to_string()),
        (_, DuplicateStatus::OnDisk) => (IconName::Copy, "Already on disk".to_string()),
        (GrabStatus::Probing, _) => (IconName::Clock, "Checking".to_string()),
        (GrabStatus::Online, _) => (IconName::Check, "Ready".to_string()),
    };
    let status_color = if offline { p.bad } else { p.fg2 };

    h_flex()
        .h(px(37.))
        .px(px(12.))
        .gap(px(12.))
        .border_t_1()
        .border_color(p.line)
        .child(
            Checkbox::new(SharedString::from(format!("grab-item-chk-{}", id.0)))
                .checked(item.selected)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_grab_item_selected(id, cx);
                })),
        )
        .child(icon(category_icon(item.category), p.fg3))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when(!item.selected, |s| s.text_color(p.fg2))
                .child(item.filename.clone()),
        )
        .child(
            h_flex()
                .w(px(240.))
                .gap(px(8.))
                .text_size(px(13.))
                .text_color(status_color)
                .child(icon(mark, status_color).size(px(14.)))
                .child(div().min_w_0().truncate().child(status)),
        )
        .child(
            div()
                .w(px(88.))
                .flex_shrink_0()
                .text_right()
                .text_color(p.fg2)
                .children(item.size.map(human_bytes)),
        )
        .child(
            Button::new(SharedString::from(format!("grab-rm-item-{}", id.0)))
                .ghost()
                .icon(icon(IconName::X, p.fg2))
                .tooltip("Remove link")
                .on_click(cx.listener(move |this, _, _, cx| this.remove_grab_item(id, cx))),
        )
}
