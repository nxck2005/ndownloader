//! Colours, font, icons, the piece drawings, and small controls shared by every page.

use gpui_kit::assets::{Assets, IconName, icon_assets};
use gpui_kit::component::{ActiveTheme as _, Icon, Theme, ThemeMode, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AssetSource, Bounds, Canvas, Div, Hsla, InteractiveElement as _, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, TestSupportExt as _, canvas,
    div, fill, point, px, rgb, rgba, size,
};
use ndownloader_core::Category;
use ndownloader_core::store::ThemeChoice;
use std::borrow::Cow;

icon_assets!(
    ExtraIcons,
    [
        AppWindow, Archive, Clipboard, Clock, Download, Film, Gauge, LayoutList, Link, List,
        Monitor, Music, Power, Puzzle, Trash, X
    ]
);

/// The component library's default icons plus the ones only this app uses.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        Assets.list(path)
    }
}

pub fn load_fonts(cx: &App) {
    let fonts = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/Geist-Regular.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../assets/fonts/Geist-Medium.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../assets/fonts/Geist-SemiBold.ttf").as_slice()),
    ];
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        eprintln!("ndownloader: failed to load the bundled font: {err}");
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Hsla,
    pub side: Hsla,
    pub card: Hsla,
    pub raise: Hsla,
    pub line: Hsla,
    pub fg: Hsla,
    pub fg2: Hsla,
    pub fg3: Hsla,
    /// A piece that has not arrived yet.
    pub cell: Hsla,
    /// A saved piece.
    pub accent: Hsla,
    /// A piece that is arriving now.
    pub head: Hsla,
    pub bad: Hsla,
}

impl Palette {
    pub fn of(cx: &App) -> Self {
        if cx.theme().is_dark() {
            Self {
                bg: rgb(0x141516).into(),
                side: rgb(0x0f1011).into(),
                card: rgb(0x1a1b1d).into(),
                raise: rgb(0x242628).into(),
                line: rgba(0xedeef014).into(),
                fg: rgb(0xededee).into(),
                fg2: rgb(0xa9abb0).into(),
                fg3: rgb(0x8f9197).into(),
                cell: rgb(0x2b2d31).into(),
                accent: rgb(0xf2a93b).into(),
                head: rgb(0xffe6b8).into(),
                bad: rgb(0xf4837f).into(),
            }
        } else {
            Self {
                bg: rgb(0xffffff).into(),
                side: rgb(0xf6f6f7).into(),
                card: rgb(0xfafafa).into(),
                raise: rgb(0xededef).into(),
                line: rgba(0x17181a1a).into(),
                fg: rgb(0x17181a).into(),
                fg2: rgb(0x4d5056).into(),
                fg3: rgb(0x66696f).into(),
                cell: rgb(0xe3e4e7).into(),
                accent: rgb(0xc46a08).into(),
                head: rgb(0xf0b768).into(),
                bad: rgb(0xc22f2b).into(),
            }
        }
    }
}

/// Switches light/dark and gives the component library our colours.
pub fn apply_theme(choice: ThemeChoice, cx: &mut App) {
    let mode = match choice {
        ThemeChoice::System => cx.window_appearance().into(),
        ThemeChoice::Dark => ThemeMode::Dark,
        ThemeChoice::Light => ThemeMode::Light,
    };
    Theme::change(mode, None, cx);
    let p = Palette::of(cx);
    Theme::update(cx, |theme| {
        theme.font_family = "Geist".into();
        theme.radius = px(8.);
        theme.radius_lg = px(16.);

        let c = &mut theme.colors;
        c.background = p.bg;
        c.foreground = p.fg;
        c.border = p.line;
        c.input = p.line;
        c.window_border = p.line;
        c.title_bar = p.bg;
        c.title_bar_border = p.line;
        c.ring = p.accent.opacity(0.5);
        c.caret = p.fg;
        c.selection = p.accent.opacity(0.3);
        c.muted = p.raise;
        c.muted_foreground = p.fg3;
        c.accent = p.raise;
        c.accent_foreground = p.fg;
        c.secondary = p.raise;
        c.secondary_hover = p.raise;
        c.secondary_active = p.cell;
        c.secondary_foreground = p.fg;
        c.popover = p.card;
        c.popover_foreground = p.fg;
        for (base, hover, active, text) in [
            (
                &mut c.primary,
                &mut c.primary_hover,
                &mut c.primary_active,
                &mut c.primary_foreground,
            ),
            (
                &mut c.button_primary,
                &mut c.button_primary_hover,
                &mut c.button_primary_active,
                &mut c.button_primary_foreground,
            ),
        ] {
            *base = p.fg;
            *hover = p.fg.opacity(0.9);
            *active = p.fg.opacity(0.8);
            *text = p.bg;
        }
        c.danger = p.bad;
        c.danger_foreground = p.bg;
        c.switch = p.cell;
        c.scrollbar_thumb = p.cell;
        c.scrollbar_thumb_hover = p.fg3;
        c.overlay = rgba(0x00000099).into();
    });
}

pub fn icon(name: IconName, color: Hsla) -> Icon {
    Icon::new(name)
        .size(px(16.))
        .flex_shrink_0()
        .text_color(color)
}

pub fn category_icon(category: Category) -> IconName {
    match category {
        Category::General => IconName::File,
        Category::Video => IconName::Film,
        Category::Audio => IconName::Music,
        Category::Archives => IconName::Archive,
        Category::Programs => IconName::AppWindow,
        Category::Documents => IconName::FileText,
    }
}

/// Square backing for an icon at the start of a row or dialog.
pub fn icon_tile(name: IconName, p: &Palette) -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .size(px(40.))
        .items_center()
        .justify_center()
        .rounded(px(10.))
        .bg(p.raise)
        .child(icon(name, p.fg2).size(px(18.)))
}

/// Shows `Ctrl` + `key`, or the Command sign on macOS.
pub fn keycap(key: &str) -> Div {
    let text = if cfg!(target_os = "macos") {
        format!("⌘{key}")
    } else {
        format!("Ctrl {key}")
    };
    div()
        .px(px(5.))
        .rounded(px(4.))
        .text_size(px(12.))
        .line_height(px(16.))
        .opacity(0.7)
        .child(text)
}

/// Frame for a row of [`segment`]s where exactly one is on.
pub fn segments(p: &Palette) -> Div {
    h_flex()
        .flex_shrink_0()
        .p(px(3.))
        .gap(px(2.))
        .rounded(px(10.))
        .border_1()
        .border_color(p.line)
        .bg(p.bg)
}

/// One choice inside [`segments`].
pub fn segment<I: Into<SharedString>>(
    id: I,
    selected: bool,
    p: &Palette,
) -> impl StatefulInteractiveElement + ParentElement + Styled + IntoElement + use<I> {
    let fg = p.fg;
    h_flex()
        .id(id.into())
        .test_support()
        .h(px(28.))
        .px(px(10.))
        .gap(px(6.))
        .justify_center()
        .rounded(px(7.))
        .text_size(px(13.))
        .cursor_pointer()
        .text_color(p.fg2)
        .hover(move |s| s.text_color(fg))
        .when(selected, |s| s.bg(p.raise).text_color(p.fg))
}

/// A row of equal pieces that fills the available width.
pub fn piece_strip(colors: Vec<Hsla>) -> Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let width = f32::from(bounds.size.width);
            // Whole-pixel edges keep every gap the same sharp line.
            let edge = |i: usize| (width * i as f32 / colors.len() as f32).round();
            for (i, color) in colors.iter().enumerate() {
                let piece = Bounds::new(
                    bounds.origin + point(px(edge(i)), px(0.)),
                    size(px((edge(i + 1) - edge(i) - 1.).max(1.)), bounds.size.height),
                );
                window.paint_quad(fill(piece, *color));
            }
        },
    )
    .w_full()
    .h(px(6.))
}

/// Square pieces laid out `cols` per row, `pitch` apart with a `gap` between them.
pub fn piece_grid(colors: Vec<Hsla>, cols: usize, pitch: f32, gap: f32) -> Canvas<()> {
    let rows = colors.len().div_ceil(cols);
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let side = px(pitch - gap);
            for (i, color) in colors.iter().enumerate() {
                let at = point(px((i % cols) as f32 * pitch), px((i / cols) as f32 * pitch));
                window.paint_quad(fill(
                    Bounds::new(bounds.origin + at, size(side, side)),
                    *color,
                ));
            }
        },
    )
    .flex_shrink_0()
    .w(px(cols as f32 * pitch - gap))
    .h(px(rows as f32 * pitch - gap))
}

/// The app's mark: a download arrow made of pieces.
pub const ARROW: [&[u8; 5]; 5] = [b"..#..", b"..#..", b"#.#.#", b".###.", b"..#.."];

pub fn arrow_mark(p: &Palette) -> Canvas<()> {
    let clear = p.accent.opacity(0.);
    let colors = ARROW
        .iter()
        .flat_map(|row| row.iter())
        .map(|&c| if c == b'#' { p.accent } else { clear })
        .collect();
    piece_grid(colors, 5, 4., 1.)
}

/// The arrow at double size inside a field of waiting pieces.
pub fn empty_art(p: &Palette) -> Canvas<()> {
    const COLS: usize = 26;
    const ROWS: usize = 12;
    let colors = (0..COLS * ROWS)
        .map(|i| {
            // The 10x10 arrow sits 8 pieces in from the left and 1 from the top.
            let (col, row) = ((i % COLS).wrapping_sub(8), (i / COLS).wrapping_sub(1));
            let lit = ARROW
                .get(row / 2)
                .and_then(|line| line.get(col / 2))
                .is_some_and(|&c| c == b'#');
            match (lit, row < 2) {
                (true, true) => p.head,
                (true, false) => p.accent,
                (false, _) => p.cell,
            }
        })
        .collect();
    piece_grid(colors, COLS, 18., 3.)
}
