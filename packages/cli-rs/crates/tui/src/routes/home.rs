//! Home route, prompt and footer.

use opencode_ui::theme::tint;

use super::RouteView;

use crate::prelude::*;

// Colored pixels in the 12x10 painted region of Desktop assets/proteus-logo.svg.
// Two square pixels per terminal cell, with unpainted cells left transparent.
const PIXELS: [&[u8; 12]; 10] = [
    b"aabbcccdddee",
    b"aaabbcccddde",
    b"..ab....df..",
    b"..ab....ff..",
    b"..bb....ff..",
    b"..gg....ff..",
    b"..gg....hf..",
    b"..gi....hf..",
    b"..gi....hh..",
    b"..ii....hh..",
];
const PALETTE: [Color; 9] = [
    Color::rgb(237, 28, 36),
    Color::rgb(255, 163, 177),
    Color::rgb(111, 49, 152),
    Color::rgb(255, 126, 0),
    Color::rgb(47, 54, 153),
    Color::rgb(153, 217, 234),
    Color::rgb(34, 177, 76),
    Color::rgb(255, 194, 14),
    Color::rgb(153, 0, 48),
];

pub(crate) const LOGO_LEFT: [&str; 4] = ["              ", "█▀▀█ █▀▀█ █▀▀█", "█▄▄█ █▄▄▀ █__█", "█    █  █ ▀▀▀▀"];
pub(crate) const LOGO_RIGHT: [&str; 4] =
    ["                    ", "▀▀█▀▀ █▀▀▀ █  █ █▀▀▀", "  █   █^^~ █__█ ▀▀▀█", "  ▀   ▀▀▀▀ ▀▀▀▀ ▀▀▀▀"];
pub(crate) const GO_RIGHT: [&str; 4] = ["    ", "█▀▀█", "█  █", "▀  ▀"];

pub(crate) fn mark(row: usize) -> impl Iterator<Item = (char, Option<Color>, Option<Color>)> {
    let color = |pixel: u8| PALETTE.get(pixel.wrapping_sub(b'a') as usize).copied();
    PIXELS[row * 2].iter().zip(PIXELS[row * 2 + 1].iter()).map(move |(&top, &bottom)| {
        match (color(top), color(bottom)) {
            (Some(a), Some(b)) if a == b => ('█', Some(a), None),
            (Some(a), b) => ('▀', Some(a), b),
            (None, Some(b)) => ('▄', Some(b), None),
            _ => (' ', None, None),
        }
    })
}

pub struct Home {
    root: View,
    logo: View,
    prompt: crate::prompt::editor::Prompt,
    /// A global form owns input while visible; the prompt must not take focus.
    forms: crate::features::home_forms::HomeForms,
    slot: Rc<RefCell<Rc<opencode_plugin::SlotMount>>>,
    footer: View,
}

impl Home {
    pub fn new(tui: &Tui) -> Self {
        let app = &tui.app;
        let theme = tui.page();
        let (width, height) = app.size();
        let logo = View::new(app).column().shrink(0.0);
        paint_logo(app, &logo, &theme, width, height);
        let update = View::new(app).column().shrink(0.0);
        crate::features::update_notification::mount(tui, &update);
        let prompt = crate::prompt::editor::mount(tui, None);
        let composer = View::new(app)
            .column()
            .width(Length::percent(100.0))
            .max_width(75)
            .z_index(1000)
            .padding_edge(Edge::Top, 1)
            .shrink(0.0)
            .child(prompt.root());
        let spacer = || View::new(app).grow(1.0).min_height(0);
        let center = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .align_items(Align::Center)
            .padding_x(padding(width))
            .child(&spacer())
            .child(&View::new(app).height(3).min_height(0).shrink(1.0))
            .child(&logo)
            .child(&View::new(app).height(1).shrink(0.0))
            .child(&update)
            .child(&composer)
            .child(&spacer());
        let footer = View::new(app).column().width(Length::percent(100.0)).shrink(0.0);
        let slot = Rc::new(RefCell::new(Rc::new(footer_slot(tui, &footer))));
        let root = View::new(app).column().grow(1.0).basis(Length::Auto).min_height(0).child(&center).child(&footer);
        let forms = crate::features::home_forms::mount(tui, &root);
        let size = std::cell::Cell::new((width, height));
        let (footer_slot, painted) = (slot.clone(), logo.clone());
        root.on_resize(bind!(tui, |tui, cx, _| {
            let (width, height) = cx.app().size();
            if size.replace((width, height)) == (width, height) {
                return;
            }
            center.padding_x(padding(width));
            paint_logo(&tui.app, &painted, &tui.page(), width, height);
            let slot = footer_slot.borrow().clone();
            crate::plugins::host::changed(&tui, &Changes::everything(&tui.data), |changed| slot.sync(&*tui, changed));
            tui.app.request_redraw();
        }));
        Self { root, logo, prompt, forms, slot, footer }
    }
}

fn footer_slot(tui: &Tui, footer: &View) -> opencode_plugin::SlotMount {
    crate::plugins::host::slot(tui, footer, opencode_plugin::slot::HOME_FOOTER, &Default::default())
}

impl RouteView for Home {
    fn root(&self) -> View {
        self.root.clone()
    }

    fn sync(&self, tui: &Tui, changes: &Changes) {
        crate::features::location::follow_default(tui);
        self.prompt.sync(tui, changes);
        let slot = self.slot.borrow().clone();
        crate::plugins::host::changed(tui, changes, |changed| slot.sync(tui, changed));
        // The last form closed: the prompt takes the keys back, after any open dialog.
        let closed = self.forms.sync(tui, changes);
        self.prompt.set_disabled(self.forms.active());
        if !closed {
            return;
        }
        if tui.dialogs.is_open() {
            tui.dialogs.refocus(self.prompt.textarea());
        } else {
            self.prompt.focus(tui);
        }
    }

    fn focus_target(&self) -> Option<AnyWidget> {
        (!self.forms.active()).then(|| self.prompt.textarea().as_any())
    }

    fn restyle(&self, tui: &Tui) -> bool {
        let (width, height) = tui.app.size();
        paint_logo(&tui.app, &self.logo, &tui.page(), width, height);
        crate::features::update_notification::restyle(tui);
        self.prompt.restyle(tui);
        self.forms.restyle();
        // The footer's plugin claims take the theme in place; one that cannot mounts again with the footer.
        if !self.slot.borrow().restyle(tui) {
            self.footer.clear();
            *self.slot.borrow_mut() = Rc::new(footer_slot(tui, &self.footer));
        }
        true
    }
}

fn padding(width: u16) -> u16 {
    if width < 44 { 1 } else { 2 }
}

pub(crate) fn paint_logo(app: &App, logo: &View, theme: &Theme, width: u16, height: u16) {
    logo.clear();
    if height < 13 || width < 14 {
        return;
    }
    for row in 0..5 {
        let mut line: Vec<_> = mark(row)
            .map(|(ch, fg, bg)| {
                let mut style = Style::new();
                if let Some(color) = fg {
                    style = style.fg(color);
                }
                if let Some(color) = bg {
                    style = style.bg(color);
                }
                Span::styled(ch.to_string(), style)
            })
            .collect();
        if width >= 54 {
            line.push(Span::styled("   ", Style::new()));
            if row < 4 {
                line.extend(spans(theme, LOGO_LEFT[row], theme.text.base, true));
                line.push(Span::styled(" ", Style::new()));
                line.extend(spans(theme, LOGO_RIGHT[row], theme.text.base, true));
            }
        }
        logo.add(&Text::new(app, line).selectable(false));
    }
}

#[cfg(test)]
mod brand_tests {
    use super::*;
    #[test]
    fn mark_preserves_the_desktop_colors_and_transparent_counters() {
        let cells: Vec<_> = (0..5).flat_map(mark).collect();
        assert_eq!(cells.len(), 60);
        assert_eq!(cells.iter().filter(|v| v.0 == ' ').count(), 32);
        assert!(PALETTE.iter().all(|c| cells.iter().any(|(_, a, b)| a.as_ref() == Some(c) || b.as_ref() == Some(c))));
        assert_eq!(cells[2], ('▀', Some(PALETTE[1]), Some(PALETTE[0])));
        assert!(LOGO_LEFT.iter().all(|s| s.chars().count() == 14));
        assert!(LOGO_RIGHT.iter().all(|s| s.chars().count() == 20));
    }
}

/// `renderLine`: one span per cell, so each shadow cell gets its own colors.
fn spans(theme: &Theme, line: &str, fg: Color, bold: bool) -> Vec<Span<'static>> {
    let shadow = tint(theme.background.base, fg, 0.25);
    let attributes = if bold { Attributes::BOLD } else { Attributes::NONE };
    line.chars()
        .map(|char| {
            let (text, style) = match char {
                '_' => (' ', Style::new().fg(fg).bg(shadow)),
                '^' => ('▀', Style::new().fg(fg).bg(shadow)),
                '~' => ('▀', Style::new().fg(shadow)),
                ',' => ('▄', Style::new().fg(shadow)),
                char => (char, Style::new().fg(fg)),
            };
            Span::styled(text.to_string(), style.add(attributes))
        })
        .collect()
}
