//! Horizontal session tab strip.

use std::time::Instant;

use opencode_ui::theme::tint;
use opentui::app::{AnimationTick, Tick};
use opentui::input::{MouseButton, MouseEvent, MouseEventKind};
use unicode_width::UnicodeWidthStr;

use super::marquee::Marquee;
use super::model::{self, NEW_SESSION_TAB_TITLE, Tab};
use super::paint::{MarkerFade, feedback, hold, indicator, paint_pulse, spinner_fps, step};
use super::pulse::{self, Pulse};
use super::{NEW_TAB, Status, observe_markers};

use crate::prelude::*;

const ADD_TAB_WIDTH: usize = 3;

pub struct Strip {
    tui: Weak<Tui>,
    start: Cell<usize>,
    hovered: Option<String>,
    close_hovered: bool,
    plus_hovered: bool,
    pressed: Option<String>,
    plus_pressed: bool,
    dragged: bool,
    preview: Option<(String, usize)>,
    /// The last painted slots, for hit tests: `(x, width, session)`.
    slots: RefCell<Vec<(usize, usize, String)>>,
    plus: Cell<Option<usize>>,
    pulses: RefCell<HashMap<String, Pulse>>,
    fades: RefCell<HashMap<String, MarkerFade>>,
    spins: RefCell<HashMap<String, u64>>,
    /// The strip's ticks while a spinner shows and while a pulse moves.
    spin: RefCell<Option<AnimationTick>>,
    pulse: RefCell<Option<AnimationTick>>,
    /// The hovered tab's scrolling title.
    marquee: Marquee,
    /// Per painted tab: its title and the cells it has while hovered.
    titles: RefCell<HashMap<String, (String, usize)>>,
    /// The title of each item of the strip, kept until the items or a session's info change.
    names: RefCell<Option<Names>>,
}

/// The items the strip last named, and the title of each.
type Names = (Rc<[Tab]>, Vec<String>);

pub fn new(app: &App, tui: Weak<Tui>) -> Custom<Strip> {
    let strip = Custom::new(
        app,
        Strip {
            tui,
            start: Cell::new(0),
            hovered: None,
            close_hovered: false,
            plus_hovered: false,
            pressed: None,
            plus_pressed: false,
            dragged: false,
            preview: None,
            slots: RefCell::default(),
            plus: Cell::new(None),
            pulses: RefCell::default(),
            fades: RefCell::default(),
            spins: RefCell::default(),
            spin: RefCell::default(),
            pulse: RefCell::default(),
            marquee: Marquee::default(),
            titles: RefCell::default(),
            names: RefCell::default(),
        },
    )
    .height(1)
    .shrink(0.0)
    .z_index(1);
    // Runs before `Strip::mouse`, so it may read the component.
    let hover = strip.clone();
    strip.on_mouse(move |_, event| {
        if event.kind == MouseEventKind::Moved {
            let x = i32::from(event.x) - hover.element().rect().screen_x.floor() as i32;
            let clickable = hover.with(|strip| strip.slot_at(x).is_some() || strip.on_plus(x));
            hover.mouse_pointer(opencode_ui::click_pointer(clickable));
        }
    })
}

pub fn leave(app: &App, strip: &Custom<Strip>) {
    strip.update(|strip| {
        strip.marquee.reset(app);
        strip.hovered = None;
        strip.close_hovered = false;
        strip.plus_hovered = false;
    });
}

/// Drops the pulses and spinners while the strip is hidden, as its tabs unmount. Its ticks park while it is hidden,
/// and its next paint keeps or drops them.
pub fn forget(strip: &Custom<Strip>) {
    strip.with(|strip| {
        strip.pulses.borrow_mut().clear();
        strip.fades.borrow_mut().clear();
        strip.spins.borrow_mut().clear();
    });
}

pub fn fading(strip: &Custom<Strip>, now: Instant) -> bool {
    strip.with(|strip| strip.fades.borrow().values().any(|marker| marker.moving(now)))
}

pub fn observe(strip: &Custom<Strip>, tui: &Tui, changes: &Changes) {
    strip.with(|strip| {
        if changes.sessions() {
            strip.names.take();
        }
        observe_markers(&strip.fades, tui);
    });
}

struct Palette {
    pub unread: Color,
    pub active_number: Color,
    pub idle_number: Color,
}

impl Strip {
    /// `onMouseOver` of the tab under the pointer, or `onMouseOut` of the one it left.
    fn hover_marquee(&self, app: &App, session: Option<&str>) {
        let Some(tui) = self.tui.upgrade() else { return };
        self.marquee.hover(app, session, self.hovered.as_deref(), &self.titles, || {
            opencode_ui::motion::enabled(tui.config().info.animations)
        });
    }

    /// The open tabs, as a drag would reorder them, then the new-session tab while it shows. Shared with
    /// [`super::Tabs::tabs`] unless either changes them.
    fn items(&self, tui: &Tui) -> (Rc<[Tab]>, bool) {
        let tabs = tui.tabs.tabs(tui);
        let new_tab = tui.tabs.new_tab();
        let extra = new_tab.then(|| Tab::new(NEW_TAB, Some(NEW_SESSION_TAB_TITLE.to_owned())));
        (model::preview(&tabs, self.preview.as_ref(), extra).map_or(tabs, Rc::from), new_tab)
    }

    /// Each item's title: the store's, else the tab's, else the default.
    fn names(&self, tui: &Tui, items: &Rc<[Tab]>) -> std::cell::Ref<'_, [String]> {
        if !self.names.borrow().as_ref().is_some_and(|(named, _)| Rc::ptr_eq(named, items)) {
            let titles = tui.data.read(|state| {
                items
                    .iter()
                    .map(|tab| tab.display_title(state.session(&tab.session_id).and_then(|s| s.title.as_deref())))
                    .collect()
            });
            *self.names.borrow_mut() = Some((items.clone(), titles));
        }
        std::cell::Ref::map(self.names.borrow(), |names| names.as_ref().map_or(&[][..], |(_, titles)| &titles[..]))
    }

    fn slot_at(&self, x: i32) -> Option<String> {
        self.slots
            .borrow()
            .iter()
            .find(|(start, width, _)| x >= *start as i32 && x < (start + width) as i32)
            .map(|(_, _, session)| session.clone())
    }

    fn on_plus(&self, x: i32) -> bool {
        self.plus.get().is_some_and(|plus| x >= plus as i32 && x < (plus + ADD_TAB_WIDTH) as i32)
    }
}

impl Component for Strip {
    fn paint(&self, painter: &mut Painter<'_>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let theme = tui.page();
        let animations = opencode_ui::motion::enabled(tui.config().info.animations);
        let numbers = matches!(tui.config().tabs.indicators, opencode_local::cli_config::TabsIndicators::Numbers);
        let (items, new_tab) = self.items(&tui);
        let active = if new_tab { Some(NEW_TAB.to_owned()) } else { tui.tabs.current(&tui) };
        let show_plus = !new_tab;
        let width = painter.width() as i64;
        let ids: Vec<&str> = items.iter().map(|tab| tab.session_id.as_str()).collect();
        let layout = model::layout(
            &ids,
            active.as_deref(),
            width - if show_plus { ADD_TAB_WIDTH as i64 } else { 0 },
            self.start.get(),
        );
        self.start.set(layout.start);
        let palette = Palette {
            unread: theme.accent().step(200),
            active_number: theme.interactive().step(200),
            idle_number: tint(theme.text.formfield.base, theme.background.base, 0.55),
        };
        let names = self.names(&tui, &items);
        let titles = &names[layout.visible()];

        let mut x = 0usize;
        if layout.before > 0 {
            painter.text(0, 0, &format!("◀{}", layout.before), Style::new().fg(theme.text.muted));
            x += model::overflow_width(layout.before);
        }
        let number_width = items.len().to_string().len().max(2);
        // A marquee whose tab left the strip ends.
        if self.marquee.active().is_some_and(|active| !items.iter().any(|tab| tab.session_id == active)) {
            self.marquee.reset(&tui.app);
        }
        let marquee_session = self.marquee.active();
        let mut marquee_titles = self.titles.borrow_mut();
        // The last paint's slots, overwritten in place: a tab painted again keeps its owned ID.
        let mut slots = self.slots.take();
        let mut pulses = self.pulses.borrow_mut();
        let mut markers = self.fades.borrow_mut();
        let mut spins = self.spins.borrow_mut();
        let mut spinning = Vec::new();
        let now = tui.app.now();
        for (offset, tab) in items[layout.visible()].iter().enumerate() {
            let index = layout.start + offset;
            let tab_width = layout.widths[offset].max(1);
            let session = tab.session_id.as_str();
            let status = if session == NEW_TAB { Status::default() } else { tui.tabs.status(&tui, session) };
            let selected = active.as_deref() == Some(session);
            let hovered = self.hovered.as_deref() == Some(session);
            let dragged = self.dragged && self.pressed.as_deref() == Some(session);
            let selection = f64::from(u8::from(selected));
            let activity = f64::from(u8::from(status.complete()));
            let lifted = (hovered || dragged) && !selected;
            let base = if lifted { theme.background.action.primary.hovered } else { theme.background.base };
            let background =
                tint(base, theme.decrease(&theme.background.raised.base, 1), if dragged { 1.0 } else { selection });
            let feedback = feedback(&status, &theme);
            let glow_level = if selected && status.attention.is_some() { 0.7 } else { 1.0 };
            let glow_color = tint(background, feedback.unwrap_or(palette.unread), glow_level);
            let glows = status.attention.is_some() || (!selected && !status.busy && status.unread.is_some());
            let left = x as i32;
            painter.fill(left, 0, tab_width as u32, 1, background);

            let input = pulse::Input {
                active: status.runs(),
                prompt_pulse: status.prompt_pulse,
                complete: status.complete() && status.attention.is_none(),
                glow: glows,
            };
            // Keyed lookups first: an owned key only for a tab seen for the first time.
            match pulses.get_mut(session) {
                Some(pulse) => {
                    pulse.set_enabled(animations);
                    pulse.set(input);
                }
                None => drop(pulses.insert(session.to_owned(), Pulse::mount(animations, input))),
            }
            let pulse = &pulses[session];
            let colors = pulse::Colors {
                background,
                color: tint(background, theme.text.base, 0.45),
                glow: glow_color,
                flash: tint(background, theme.text.base, 0.65),
                completion: palette.unread,
                glow_tail: pulse::GLOW_TAIL,
                flash_tail: None,
            };
            let sweep = pulse.level(tab_width);
            paint_pulse(painter, left, 0, pulse::paint(pulse, &colors, None, tab_width));

            let foreground = if hovered { theme.text.base } else { tint(theme.text.muted, theme.text.base, selection) };
            let runs = status.runs();
            let number = {
                let base = if hovered && !selected {
                    foreground
                } else {
                    tint(palette.idle_number, tint(theme.text.base, background, 0.25), selection)
                };
                let color = if runs {
                    palette.active_number
                } else {
                    feedback.unwrap_or_else(|| tint(base, palette.unread, activity))
                };
                tint(color, theme.text.base, 0.15 * sweep)
            };
            let bold = selected || dragged;
            let label = if session == NEW_TAB { "+".to_owned() } else { (index + 1).to_string() };
            let unread_color = feedback.unwrap_or(palette.unread);
            if !markers.contains_key(session) {
                markers.insert(session.to_owned(), MarkerFade::new(&status, unread_color));
            }
            let marker = markers.get_mut(session).expect("inserted above");
            marker.set(&status, unread_color, animations, now);
            let faded = marker.color(&status, background, theme.text.base, now);
            // `TabIndicator` mounts a `<spinner>` while the tab runs with animations on and no numbers.
            let spinner = runs && animations && !numbers;
            let step = if spinner { *spins.entry(session.to_owned()).or_insert(0) } else { 0 };
            if spinner {
                spinning.push(session.to_owned());
            }
            let (glyph, unread) = indicator(&status, &label, "", numbers, animations, faded.is_some(), step);
            // The strip's `TabIndicator` takes no `selected`, so a selected tab's marker fades too.
            let indicator_color = if numbers {
                number
            } else if let Some(color) = faded {
                color
            } else if selected {
                number
            } else if unread {
                feedback.unwrap_or(palette.unread)
            } else {
                number
            };
            let glyph_width = glyph.width();
            let mut style = Style::new().fg(indicator_color);
            if bold {
                style = style.bold();
            }
            painter.text(left + number_width as i32 - glyph_width as i32, 0, glyph, style);

            let resting = tab_width.saturating_sub(1 + number_width).max(1);
            let available = if hovered { resting.saturating_sub(2).max(1) } else { resting };
            let title = &titles[offset];
            let hovered_width = resting.saturating_sub(2).max(1);
            match marquee_titles.get_mut(session) {
                Some(entry) => {
                    entry.0.clone_from(title);
                    entry.1 = hovered_width;
                }
                None => drop(marquee_titles.insert(session.to_owned(), (title.clone(), hovered_width))),
            }
            let scrolling = marquee_session.as_deref() == Some(session);
            let label = self.marquee.title(title, available, scrolling, now);
            label.draw(painter, (left + number_width as i32 + 1, 0), background, bold, |character| {
                if glows {
                    tint(
                        foreground,
                        glow_color,
                        0.12 * pulse::unread_glow_intensity(1 + number_width + character, tab_width),
                    )
                } else {
                    foreground
                }
            });
            if hovered && tab_width >= 2 {
                let color =
                    if self.close_hovered { theme.text.base } else { tint(theme.text.muted, theme.text.base, 0.6) };
                painter.text(left + tab_width as i32 - 2, 0, "✕", Style::new().fg(color));
            }
            match slots.get_mut(offset) {
                Some(slot) if slot.2 == session => (slot.0, slot.1) = (x, tab_width),
                Some(slot) => *slot = (x, tab_width, session.to_owned()),
                None => slots.push((x, tab_width, session.to_owned())),
            }
            x += tab_width;
        }
        slots.truncate(layout.widths.len());
        // A tab's `TabPulse` and spinner unmount with it: drop those of tabs no longer painted.
        pulses.retain(|session, _| slots.iter().any(|(_, _, painted)| painted == session));
        spins.retain(|session, _| spinning.contains(session));
        let (live, spin) = (pulses.values().any(Pulse::live), !spins.is_empty());
        drop((pulses, spins));
        // Both tick only while the strip is drawn. The clock shares their frames: 20 a second while a tab runs.
        hold(&self.spin, spin, || {
            tui.frame.strip.on_animation_tick(
                spinner_fps(),
                bind!(tui.weak(), |tui, _, tick: Tick| {
                    tui.frame.strip.with(|strip| step(&strip.spins, tick.ticks));
                }),
            )
        });
        hold(&self.pulse, live, || {
            tui.frame.strip.on_animation_tick(
                pulse::FPS,
                bind!(tui.weak(), |tui, _, tick: Tick| {
                    let strip = &tui.frame.strip;
                    strip.update(|strip| {
                        strip.pulses.borrow_mut().values_mut().for_each(|pulse| pulse.advance(tick.elapsed))
                    });
                }),
            )
        });
        markers.retain(|session, _| slots.iter().any(|(_, _, painted)| painted == session));
        if markers.values().any(|marker| marker.moving(now)) {
            crate::frame::wake_markers(&tui);
        }
        drop(markers);
        if layout.after > 0 {
            painter.text(x as i32, 0, &format!(" {}▶", layout.after), Style::new().fg(theme.text.muted));
            x += model::overflow_width(layout.after);
        }
        self.plus.set(None);
        if show_plus {
            let style = if self.plus_hovered {
                Style::new().fg(theme.text.base).bg(theme.background.action.primary.hovered)
            } else {
                Style::new().fg(theme.text.muted).bg(Color::TRANSPARENT)
            };
            painter.text(x as i32, 0, " + ", style);
            self.plus.set(Some(x));
        }
        marquee_titles.retain(|session, _| slots.iter().any(|(_, _, painted)| painted == session));
        drop(marquee_titles);
        *self.slots.borrow_mut() = slots;
    }

    fn mouse(&mut self, cx: &mut Cx<'_>, event: &MouseEvent, local: (i32, i32)) -> bool {
        let x = local.0;
        let on_plus = self.on_plus(x);
        let slot = self.slot_at(x);
        let close = |session: &str, slots: &[(usize, usize, String)]| {
            slots
                .iter()
                .find(|(_, _, id)| id == session)
                .is_some_and(|(start, width, _)| x == (start + width) as i32 - 2)
        };
        let defer = |cx: &mut Cx<'_>, run: Box<dyn FnOnce(&Tui)>| {
            cx.defer(bind!(self.tui, |tui, _| run(&tui)));
        };
        match event.kind {
            MouseEventKind::Moved => {
                if slot != self.hovered {
                    self.hover_marquee(cx.app(), slot.as_deref());
                }
                self.hovered = slot.clone();
                self.close_hovered = slot.as_deref().is_some_and(|session| close(session, &self.slots.borrow()));
                self.plus_hovered = on_plus;
                if let Some(tui) = self.tui.upgrade() {
                    crate::frame::pointer::seen(&tui, event);
                }
                true
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                let Some(session) = slot else { return false };
                self.pressed = None;
                defer(cx, Box::new(move |tui| super::close(tui, (session != NEW_TAB).then_some(session.as_str()))));
                true
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.dragged = false;
                self.plus_pressed = on_plus;
                self.pressed = slot.clone();
                if slot.is_some() {
                    self.hover_marquee(cx.app(), slot.as_deref());
                    self.hovered = slot;
                }
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(source) = self.pressed.clone().filter(|source| source != NEW_TAB) else { return false };
                self.dragged = true;
                let Some(tui) = self.tui.upgrade() else { return false };
                let tabs = tui.tabs.tabs(&tui);
                let target = self
                    .slots
                    .borrow()
                    .iter()
                    .position(|(start, width, _)| x < (start + width) as i32)
                    .unwrap_or(self.slots.borrow().len().saturating_sub(1))
                    + self.start.get();
                let target = target.min(tabs.len().saturating_sub(1));
                let from = tabs.iter().position(|tab| tab.session_id == source);
                if from != Some(target) {
                    self.preview = Some((source, target));
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let plus = std::mem::take(&mut self.plus_pressed) && on_plus;
                let source = self.pressed.take();
                let dragged = std::mem::take(&mut self.dragged);
                let preview = self.preview.take();
                if plus {
                    defer(cx, Box::new(super::add));
                    return true;
                }
                let Some(source) = source else { return false };
                let closing = !dragged
                    && self.hovered.as_deref() == Some(source.as_str())
                    && close(&source, &self.slots.borrow());
                defer(
                    cx,
                    Box::new(move |tui| {
                        if closing {
                            super::close(tui, (source != NEW_TAB).then_some(source.as_str()));
                            return;
                        }
                        if let Some((session, index)) = preview.filter(|(session, _)| *session == source) {
                            super::reorder(tui, &session, index);
                        }
                        if source != NEW_TAB {
                            super::select(tui, &source);
                        }
                    }),
                );
                true
            }
            _ => false,
        }
    }
}
