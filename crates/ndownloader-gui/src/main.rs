//! GPUI desktop application shell for `ndownloader`.

extern crate gpui_kit as gpui;

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, Theme, ThemeMode,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TaskExt as _, TestSupportExt as _, Window, WindowBounds, WindowOptions, div, px, size,
};
use ndownloader_core::Category;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NavSection {
    AllDownloads,
    Active,
    Completed,
    LinkGrabber,
    Category(Category),
}

impl NavSection {
    fn id(self) -> &'static str {
        match self {
            Self::AllDownloads => "nav-all",
            Self::Active => "nav-active",
            Self::Completed => "nav-completed",
            Self::LinkGrabber => "nav-linkgrabber",
            Self::Category(Category::General) => "nav-cat-general",
            Self::Category(Category::Video) => "nav-cat-video",
            Self::Category(Category::Audio) => "nav-cat-audio",
            Self::Category(Category::Archives) => "nav-cat-archives",
            Self::Category(Category::Programs) => "nav-cat-programs",
            Self::Category(Category::Documents) => "nav-cat-documents",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::AllDownloads => "All Downloads",
            Self::Active => "Active",
            Self::Completed => "Completed",
            Self::LinkGrabber => "LinkGrabber",
            Self::Category(cat) => cat.label(),
        }
    }
}

struct AppShell {
    section: NavSection,
    status_note: SharedString,
}

impl AppShell {
    fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self {
            section: NavSection::AllDownloads,
            status_note: "0 active · 0 B/s · M0 workspace scaffold".into(),
        }
    }

    fn select_section(&mut self, section: NavSection, cx: &mut Context<Self>) {
        self.section = section;
        cx.notify();
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if cx.theme().is_dark() {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        Theme::change(next, Some(window), cx);
        cx.notify();
    }

    fn render_nav_item(
        &self,
        section: NavSection,
        badge: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = self.section == section;
        let theme = cx.theme();
        let hover_bg = theme.sidebar_accent;
        let badge_bg = theme.muted;
        let badge_fg = theme.muted_foreground;
        let bg = if selected { hover_bg } else { theme.sidebar };
        let fg = if selected {
            theme.sidebar_accent_foreground
        } else {
            theme.sidebar_foreground
        };

        h_flex()
            .id(ElementId::Name(section.id().into()))
            .test_support()
            .w_full()
            .px_2p5()
            .py_1p5()
            .rounded_md()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .bg(bg)
            .text_color(fg)
            .text_sm()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_section(section, cx);
            }))
            .child(section.title())
            .when_some(badge, move |this, count| {
                this.child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .text_xs()
                        .bg(badge_bg)
                        .text_color(badge_fg)
                        .child(count),
                )
            })
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sidebar_bg = theme.sidebar;
        let sidebar_border = theme.sidebar_border;
        let muted_fg = theme.muted_foreground;

        v_flex()
            .w(px(216.))
            .h_full()
            .flex_shrink_0()
            .bg(sidebar_bg)
            .border_r_1()
            .border_color(sidebar_border)
            .p_3()
            .gap_4()
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().font_semibold().child("ndownloader"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(env!("CARGO_PKG_VERSION")),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(self.render_nav_item(NavSection::AllDownloads, None, cx))
                    .child(self.render_nav_item(NavSection::Active, Some("0"), cx))
                    .child(self.render_nav_item(NavSection::Completed, Some("0"), cx))
                    .child(self.render_nav_item(NavSection::LinkGrabber, Some("0"), cx)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("CATEGORIES"),
                    )
                    .children(
                        Category::ALL
                            .into_iter()
                            .filter(|c| *c != Category::General)
                            .map(|cat| self.render_nav_item(NavSection::Category(cat), None, cx)),
                    ),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_dark = theme.is_dark();

        h_flex()
            .h(px(48.))
            .w_full()
            .px_4()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("active-section-title")
                    .test_support()
                    .text_base()
                    .font_semibold()
                    .child(self.section.title()),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("add-url")
                            .primary()
                            .small()
                            .label("Add URL")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.status_note =
                                    "Add URL dialog and engine wiring land in M1–M2".into();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("toggle-theme")
                            .ghost()
                            .small()
                            .label(if is_dark { "Light" } else { "Dark" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx);
                            })),
                    ),
            )
    }

    fn render_empty_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let subtitle = match self.section {
            NavSection::LinkGrabber => {
                "Clipboard URLs and batch-probed packages will appear here in M3."
            }
            _ => "No downloads yet. Parallel ranged engine and virtualized queue arrive in M1–M2.",
        };

        v_flex()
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
                    .text_color(theme.foreground)
                    .child(format!("{} is empty", self.section.title())),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(subtitle),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        h_flex()
            .h(px(28.))
            .w_full()
            .px_4()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(self.status_note.clone())
            .child("HTTP/1.1 · adaptive chunks · .ndpart")
    }
}

impl Render for AppShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        h_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .child(self.render_toolbar(cx))
                    .child(self.render_empty_body(cx))
                    .child(self.render_status_bar(cx)),
            )
    }
}

fn default_window_bounds(cx: &App) -> Bounds<Pixels> {
    Bounds::centered(None, size(px(1100.), px(700.)), cx)
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            Theme::sync_system_appearance(None, cx);

            let bounds = default_window_bounds(cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| AppShell::new(window, cx)),
            )
            .detach_and_log_err(cx);
        });
}

#[cfg(test)]
mod tests {
    use super::{AppShell, NavSection};
    use gpui_kit::base::Root;
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, px, size};

    #[gpui_kit::test]
    fn sidebar_navigation_and_theme_toggle_work(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        let mut shell: Option<Entity<AppShell>> = None;
        let window = cx.open_window(size(px(1000.), px(640.)), |window, cx| {
            let view = cx.new(|cx| AppShell::new(window, cx));
            shell = Some(view.clone());
            Root::new(view, window, cx)
        });
        let shell = shell.expect("AppShell mounted");

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(shell.read(cx).section, NavSection::AllDownloads);

            window.click("nav-linkgrabber", cx);
            assert_eq!(shell.read(cx).section, NavSection::LinkGrabber);

            let before_dark = cx.theme().is_dark();
            window.click("toggle-theme", cx);
            assert_ne!(cx.theme().is_dark(), before_dark);
        })
        .expect("window update succeeded");
    }
}
