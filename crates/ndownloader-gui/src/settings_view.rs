//! Settings page. Every change is saved at once.

use crate::app::{AppShell, on_click_open};
use crate::browsers::Browser;
use crate::dialogs::{connected_mark, open_folder_dialog, open_speed_limit_dialog};
use crate::format::{human_rate, short_dir};
use crate::torrent_dialogs::{
    open_seeding_limits_dialog, open_torrent_folder_dialog, open_torrent_port_dialog,
    open_torrent_speed_limit_dialog,
};
use crate::ui::{Palette, icon, segment, segments};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use ndownloader_core::store::{AppSettings, ListLayout, ThemeChoice};
use ndownloader_torrent::store::{EncryptionMode, TorrentSettings};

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
                        .child(connections(shell, p, cx))
                        .child(torrents_card(shell, p, cx)),
                )
                .child(
                    column()
                        .child(window_card(shell, p, cx))
                        .child(browsers(shell, p, cx))
                        .children(shell.updater.is_some().then(|| updates(shell, p, cx)))
                        .children(
                            shell
                                .torrent_init_error()
                                .is_none()
                                .then(|| torrent_network_card(shell, p, cx)),
                        ),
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
    let step = |suffix: &str,
                name,
                tip: &'static str,
                disabled: bool,
                next: usize,
                cx: &mut Context<AppShell>| {
        Button::new(SharedString::from(format!("{id}-{suffix}")))
            .ghost()
            .icon(icon(name, p.fg2).size(px(14.)))
            .tooltip(tip)
            .disabled(disabled)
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
            value <= 1,
            value.saturating_sub(1).clamp(1, 32),
            cx,
        ))
        .child(
            div()
                .w(px(24.))
                .text_center()
                .font_weight(FontWeight::MEDIUM)
                .child(value.to_string()),
        )
        .child(step(
            "more",
            IconName::Plus,
            "More",
            value >= 32,
            value.saturating_add(1).clamp(1, 32),
            cx,
        ))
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
            "HTTP speed limit",
            "Shared by all HTTP downloads",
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
            "Keep running when closed",
            "Downloads carry on in the tray until you quit",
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

fn updates(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let rows = vec![row(
        "Update automatically",
        concat!(
            "You have ",
            env!("CARGO_PKG_VERSION"),
            ". New versions install when you quit"
        ),
        toggle(
            "settings-auto-update",
            shell.settings().auto_update,
            p,
            cx,
            |s, on| s.auto_update = on,
        ),
        p,
    )];
    card("Updates", rows, p)
}

fn browsers(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let browser = |id: &'static str, name, browser, cx: &mut Context<AppShell>| {
        let connected = shell.browser_connected(browser);
        let (note, label) = if connected {
            ("Downloads open here", "Set up again")
        } else {
            ("Adds the ndownloader extension", "Set up")
        };
        let set_up = Button::new(id)
            .outline()
            .label(label)
            .on_click(on_click_open(cx, move |shell, window, cx| {
                AppShell::set_up_browser(shell, browser, window, cx);
            }));
        let control = h_flex()
            .gap(px(12.))
            .when(connected, |s| s.child(connected_mark(p)))
            .child(set_up);
        row(name, note, control, p)
    };
    let rows = vec![
        browser("settings-setup-firefox", "Firefox", Browser::Firefox, cx),
        browser(
            "settings-setup-chromium",
            "Chrome, Brave, Edge",
            Browser::Chromium,
            cx,
        ),
    ];
    card("Browsers", rows, p)
}

fn torrent_toggle(
    id: &'static str,
    on: bool,
    p: &Palette,
    cx: &mut Context<AppShell>,
    set: fn(&mut TorrentSettings, bool),
) -> Switch {
    Switch::new(id)
        .checked(on)
        .color(p.accent)
        .on_click(cx.listener(move |this, on: &bool, _, cx| {
            let on = *on;
            this.update_torrent_settings(move |ts| set(ts, on), cx);
        }))
}

fn torrent_stepper(
    id: &str,
    value: usize,
    p: &Palette,
    cx: &mut Context<AppShell>,
    field: fn(&mut TorrentSettings) -> &mut usize,
) -> Div {
    let step = |suffix: &str,
                name,
                tip: &'static str,
                disabled: bool,
                next: usize,
                cx: &mut Context<AppShell>| {
        Button::new(SharedString::from(format!("{id}-{suffix}")))
            .ghost()
            .icon(icon(name, p.fg2).size(px(14.)))
            .tooltip(tip)
            .disabled(disabled)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_torrent_settings(move |ts| *field(ts) = next, cx);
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
            value <= 1,
            value.saturating_sub(1).clamp(1, 32),
            cx,
        ))
        .child(
            div()
                .w(px(24.))
                .text_center()
                .font_weight(FontWeight::MEDIUM)
                .child(value.to_string()),
        )
        .child(step(
            "more",
            IconName::Plus,
            "More",
            value >= 32,
            value.saturating_add(1).clamp(1, 32),
            cx,
        ))
}

fn seeding_policy_summary(ts: &TorrentSettings) -> String {
    match (ts.default_max_ratio, ts.default_max_seed_minutes) {
        (None, None) => "Seed forever".into(),
        (Some(r), None) if r <= 0.0 => "Stop at 100%".into(),
        (Some(r), None) => format!("Ratio {r:.2}"),
        (None, Some(m)) => format!("{m} min"),
        (Some(r), Some(m)) => format!("Ratio {r:.2} or {m} min"),
    }
}

fn torrents_card(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    if let Some(err) = shell.torrent_init_error() {
        let rows = vec![
            h_flex()
                .px(px(16.))
                .py(px(14.))
                .gap(px(10.))
                .text_size(px(13.))
                .text_color(p.bad)
                .child(icon(IconName::TriangleAlert, p.bad))
                .child(div().flex_1().min_w_0().child(err.to_string()))
                .into_any_element(),
        ];
        return card("Torrents", rows, p);
    }

    let ts = shell.torrent_settings();
    let speed_label = match (ts.download_limit_bps > 0, ts.upload_limit_bps > 0) {
        (false, false) => "None".into(),
        (true, false) => format!("↓ {}", human_rate(ts.download_limit_bps as f64)),
        (false, true) => format!("↑ {}", human_rate(ts.upload_limit_bps as f64)),
        (true, true) => format!(
            "↓ {} / ↑ {}",
            human_rate(ts.download_limit_bps as f64),
            human_rate(ts.upload_limit_bps as f64)
        ),
    };
    let rows = vec![
        row(
            "Torrent folder",
            short_dir(&ts.default_dir),
            Button::new("settings-torrent-folder")
                .outline()
                .label("Change")
                .on_click(on_click_open(cx, open_torrent_folder_dialog)),
            p,
        ),
        row(
            "Torrent speed limits",
            "Shared by all torrents (separate from HTTP)",
            Button::new("settings-torrent-speed")
                .outline()
                .label(speed_label)
                .on_click(on_click_open(cx, |shell, window, cx| {
                    open_torrent_speed_limit_dialog(shell, None, window, cx);
                })),
            p,
        ),
        row(
            "Max active downloads",
            "Other torrents wait in queue",
            torrent_stepper(
                "settings-torrent-max-downloads",
                ts.max_active_downloads,
                p,
                cx,
                |s| &mut s.max_active_downloads,
            ),
            p,
        ),
        row(
            "Max active seeds",
            "Simultaneous seeding torrents",
            torrent_stepper(
                "settings-torrent-max-seeds",
                ts.max_active_seeds,
                p,
                cx,
                |s| &mut s.max_active_seeds,
            ),
            p,
        ),
        row(
            "Default seeding limit",
            seeding_policy_summary(&ts),
            Button::new("settings-torrent-seeding")
                .outline()
                .label("Change")
                .on_click(on_click_open(cx, |shell, window, cx| {
                    open_seeding_limits_dialog(shell, None, window, cx);
                })),
            p,
        ),
    ];
    card("Torrents", rows, p)
}

fn torrent_network_card(shell: &AppShell, p: &Palette, cx: &mut Context<AppShell>) -> Div {
    let ts = shell.torrent_settings();
    let enc = |id: &'static str,
               label: &'static str,
               mode: EncryptionMode,
               cx: &mut Context<AppShell>| {
        let on = ts.encryption_mode == mode;
        segment(id, on, p)
            .px(px(8.))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_torrent_settings(move |s| s.encryption_mode = mode, cx);
            }))
            .child(label)
    };
    let rows = vec![
        row(
            "Listening port",
            format!("Port {}", ts.listen_port),
            Button::new("settings-torrent-port")
                .outline()
                .label("Change")
                .on_click(on_click_open(cx, open_torrent_port_dialog)),
            p,
        ),
        row(
            "Encryption",
            "Peer transport encryption policy",
            segments(p)
                .child(enc(
                    "settings-torrent-enc-prefer",
                    "Prefer",
                    EncryptionMode::Prefer,
                    cx,
                ))
                .child(enc(
                    "settings-torrent-enc-require",
                    "Require",
                    EncryptionMode::Require,
                    cx,
                ))
                .child(enc(
                    "settings-torrent-enc-disable",
                    "Disable",
                    EncryptionMode::Disable,
                    cx,
                )),
            p,
        ),
        row(
            "UPnP port forwarding",
            "Ask your router to forward the listening port",
            torrent_toggle("settings-torrent-upnp", ts.enable_upnp, p, cx, |s, on| {
                s.enable_upnp = on
            }),
            p,
        ),
        row(
            "NAT-PMP port forwarding",
            "Router port mapping for Apple and BSD gateways",
            torrent_toggle(
                "settings-torrent-natpmp",
                ts.enable_natpmp,
                p,
                cx,
                |s, on| s.enable_natpmp = on,
            ),
            p,
        ),
        row(
            "DHT",
            "Find peers without a tracker (off for private torrents)",
            torrent_toggle("settings-torrent-dht", ts.enable_dht, p, cx, |s, on| {
                s.enable_dht = on
            }),
            p,
        ),
        row(
            "Peer Exchange (PEX)",
            "Share peer lists with peers (always off for private torrents)",
            torrent_toggle("settings-torrent-pex", ts.enable_pex, p, cx, |s, on| {
                s.enable_pex = on
            }),
            p,
        ),
        row(
            "Local Peer Discovery (LSD)",
            "Find peers on your local network (off for private torrents)",
            torrent_toggle("settings-torrent-lsd", ts.enable_lsd, p, cx, |s, on| {
                s.enable_lsd = on
            }),
            p,
        ),
    ];
    card("Torrent network", rows, p)
}
