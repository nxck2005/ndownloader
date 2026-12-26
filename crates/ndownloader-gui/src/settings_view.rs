//! Settings page. Every change is saved at once.

use crate::app::{AppShell, on_click_open};
use crate::dialogs::{open_folder_dialog, open_speed_limit_dialog};
use crate::format::{human_rate, short_dir};
use crate::ui::{Palette, icon, segment, segments};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use ndownloader_core::store::{AppSettings, ListLayout, ThemeChoice};

pub fn render_settings(
    shell: &AppShell,
    p: &Palette,
    cx: &mut Context<AppShell>,
) -> impl IntoElement + use<> {
    let column = || {
        v_flex()
            .flex_1()
            .min_w(px(360.))
            .max_w(px(640.))
            .gap(px(24.))
    };

    v_flex()
        .id("settings-scroll")
        .size_full()
        .overflow_y_scroll()
        .p(px(24.))
        .gap(px(24.))
        .when(shell.needs_restart(), |s| {
            s.child(
                h_flex()
                    .flex_shrink_0()
                    .px(px(16.))
                    .py(px(14.))
                    .gap(px(12.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(p.line)
                    .bg(p.card)
                    .child(icon(IconName::RotateCw, p.accent))
                    .child("Restart ndownloader to use the new download and connection settings"),
            )
        })
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_start()
                .gap(px(24.))
                .child(
                    column()
                        .child(downloads(shell, p, cx))
                        .child(connections(shell, p, cx)),
                )
                .child(
                    column()
                        .child(window_card(shell, p, cx))
                        .child(browsers(shell, p, cx)),
                ),
        )
}

fn card(title: &'static str, rows: Vec<AnyElement>, p: &Palette) -> Div {
    let line = p.line;
    v_flex()
        .gap(px(8.))
        .child(div().font_weight(FontWeight::MEDIUM).child(title))
        .child(
            v_flex()
                .rounded(px(12.))
                .border_1()
                .border_color(p.line)
                .bg(p.card)
                .children(rows.into_iter().enumerate().map(|(i, row)| {
                    div()
                        .when(i > 0, |s| s.border_t_1().border_color(line))
                        .child(row)
                })),
        )
}

fn row(
    title: &'static str,
    note: impl Into<SharedString>,
    control: impl IntoElement,
    p: &Palette,
) -> AnyElement {
    h_flex()
        .min_h(px(68.))
        .px(px(16.))
        .py(px(12.))
        .gap(px(16.))
        .child(
            v_flex().flex_1().min_w_0().child(title).child(
                div()
                    .text_size(px(13.))
                    .text_color(p.fg2)
                    .child(note.into()),
            ),
        )
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

fn toggle(
    id: &'static str,
    on: bool,
    p: &Palette,
    cx: &mut Context<AppShell>,
    set: fn(&mut AppSettings, bool),
) -> Switch {
    Switch::new(id)
        .checked(on)
        .color(p.accent)
        .on_click(cx.listener(move |this, on: &bool, _, cx| {
            let on = *on;
            this.update_settings(|s| set(s, on), cx);
        }))
}

/// Minus and plus around a number from 1 to 32.
fn stepper(
    id: &str,
    value: usize,
    p: &Palette,
    cx: &mut Context<AppShell>,
    field: fn(&mut AppSettings) -> &mut usize,
) -> Div {
    let step = |suffix: &str, name, tip: &'static str, next: usize, cx: &mut Context<AppShell>| {
        Button::new(SharedString::from(format!("{id}-{suffix}")))
            .ghost()
            .icon(icon(name, p.fg2).size(px(14.)))
            .tooltip(tip)
            .disabled(!(1..=32).contains(&next))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_settings(|s| *field(s) = next, cx);
            }))
    };
    h_flex()
        .rounded(px(8.))
        .border_1()
        .border_color(p.line)
        .bg(p.bg)
        .child(step(
            "less",
            IconName::Minus,
            "Fewer",
            value.saturating_sub(1),
            cx,
        ))
        .child(
            div()
                .w(px(24.))
                .text_center()
                .font_weight(FontWeight::MEDIUM)
                .child(value.to_string()),
        )
        .child(step("more", IconName::Plus, "More", value + 1, cx))
}

fn downloads(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let settings = shell.settings();
    let limit = settings.global_speed_limit_bps;
    let limit_label = if limit > 0 {
        human_rate(limit as f64)
    } else {
        "None".to_string()
    };
    let rows = vec![
        row(
            "Download folder",
            short_dir(&settings.default_dir),
            Button::new("settings-folder")
                .outline()
                .label("Change")
                .on_click(on_click_open(cx, open_folder_dialog)),
            p,
        ),
        row(
            "Downloads at once",
            "The rest wait in the queue",
            stepper("settings-max-active", settings.max_active, p, cx, |s| {
                &mut s.max_active
            }),
            p,
        ),
        row(
            "Speed limit",
            "Shared by all downloads",
            Button::new("settings-speed")
                .outline()
                .label(limit_label)
                .on_click(on_click_open(cx, |shell, window, cx| {
                    open_speed_limit_dialog(shell, None, window, cx);
                })),
            p,
        ),
        row(
            "Watch clipboard",
            "Copied links go to LinkGrabber",
            toggle(
                "settings-clipboard-monitor",
                settings.clipboard_monitor,
                p,
                cx,
                |s, on| s.clipboard_monitor = on,
            ),
            p,
        ),
    ];
    card("Downloads", rows, p)
}

fn connections(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let settings = shell.settings();
    let rows = vec![
        row(
            "Connections per download",
            "More can be faster on slow servers",
            stepper(
                "settings-threads",
                settings.threads_per_download,
                p,
                cx,
                |s| &mut s.threads_per_download,
            ),
            p,
        ),
        row(
            "Use HTTP/1.1 only",
            "HTTP/2 would put them all on one connection",
            toggle(
                "settings-force-http1",
                settings.force_http1,
                p,
                cx,
                |s, on| {
                    s.force_http1 = on;
                },
            ),
            p,
        ),
    ];
    card("Connections", rows, p)
}

fn window_card(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let settings = shell.settings();
    let theme =
        |id: &'static str, name, label: &'static str, choice, cx: &mut Context<AppShell>| {
            let on = settings.theme == choice;
            segment(id, on, p)
                .on_click(cx.listener(move |this, _, _, cx| this.set_theme(choice, cx)))
                .child(icon(name, if on { p.fg } else { p.fg3 }).size(px(14.)))
                .child(label)
        };
    let layout =
        |id: &'static str, name, label: &'static str, choice, cx: &mut Context<AppShell>| {
            let on = settings.list_layout == choice;
            segment(id, on, p)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_settings(|s| s.list_layout = choice, cx);
                }))
                .child(icon(name, if on { p.fg } else { p.fg3 }).size(px(14.)))
                .child(label)
        };
    let rows = vec![
        row(
            "Theme",
            "System follows your desktop",
            segments(p)
                .child(theme(
                    "settings-theme-system",
                    IconName::Monitor,
                    "System",
                    ThemeChoice::System,
                    cx,
                ))
                .child(theme(
                    "settings-theme-dark",
                    IconName::Moon,
                    "Dark",
                    ThemeChoice::Dark,
                    cx,
                ))
                .child(theme(
                    "settings-theme-light",
                    IconName::Sun,
                    "Light",
                    ThemeChoice::Light,
                    cx,
                )),
            p,
        ),
        row(
            "Download list",
            "Compact fits more on screen",
            segments(p)
                .child(layout(
                    "settings-layout-roomy",
                    IconName::LayoutList,
                    "Roomy",
                    ListLayout::Roomy,
                    cx,
                ))
                .child(layout(
                    "settings-layout-compact",
                    IconName::List,
                    "Compact",
                    ListLayout::Compact,
                    cx,
                )),
            p,
        ),
        row(
            "Close button minimizes",
            "Downloads carry on until you quit",
            toggle(
                "settings-minimize-tray",
                settings.minimize_to_tray,
                p,
                cx,
                |s, on| s.minimize_to_tray = on,
            ),
            p,
        ),
    ];
    card("Window", rows, p)
}

fn browsers(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let (firefox_ready, chromium_ready) = shell.browsers_ready();
    let done = || {
        h_flex()
            .gap(px(8.))
            .text_size(px(13.))
            .text_color(p.fg2)
            .child(icon(IconName::Check, p.fg2).size(px(14.)))
            .child("Set up")
            .into_any_element()
    };
    let firefox = if firefox_ready {
        done()
    } else {
        Button::new("settings-setup-firefox")
            .outline()
            .label("Set up")
            .on_click(cx.listener(|this, _, _, cx| this.set_up_firefox(cx)))
            .into_any_element()
    };
    let chromium = v_flex()
        .px(px(16.))
        .py(px(14.))
        .gap(px(12.))
        .child(v_flex().child("Chrome, Brave, Edge").child(
            div().text_size(px(13.)).text_color(p.fg2).child(
                "Needs the ID of the installed extension, from the browser's extensions page",
            ),
        ))
        .child(
            h_flex()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(shell.chromium_id_input()).id("settings-chromium-id")),
                )
                .child(if chromium_ready {
                    done()
                } else {
                    Button::new("settings-setup-chromium")
                        .outline()
                        .label("Set up")
                        .on_click(cx.listener(|this, _, _, cx| this.set_up_chromium(cx)))
                        .into_any_element()
                }),
        )
        .into_any_element();

    card(
        "Browsers",
        vec![
            row("Firefox", "Sends its downloads here", firefox, p),
            chromium,
        ],
        p,
    )
}
