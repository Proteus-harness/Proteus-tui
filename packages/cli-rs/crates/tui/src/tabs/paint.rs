//! Rendering primitives shared by the horizontal strip, vertical rail and title marquee.
//! No dependency on either layout, the app controller or the tab store.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use opencode_ui::theme::{Theme, tint};
use opentui::app::AnimationTick;
use opentui::prelude::{Color, Painter, Style};
use unicode_width::UnicodeWidthChar;

use super::{Attention, Status, Unread};

/// A long title fades out over its last cells.
pub(super) const FADE_WIDTH: usize = 4;
const UNREAD_MARKER: &str = "•";

/// Holds `handle` while `wanted`, made by `start` when it is missing; drops it otherwise.
pub(super) fn hold(handle: &RefCell<Option<AnimationTick>>, wanted: bool, start: impl FnOnce() -> AnimationTick) {
    if !wanted {
        drop(handle.take());
    } else if handle.borrow().is_none() {
        *handle.borrow_mut() = Some(start());
    }
}

pub(super) fn step(clock: &Cell<u64>, ticks: u64) {
    clock.set(clock.get().wrapping_add(ticks));
}

pub(super) fn spinner_fps() -> f64 {
    1.0 / opencode_ui::motion::SPINNER_INTERVAL.as_secs_f64()
}

pub(super) fn feedback(status: &Status, theme: &Theme) -> Option<Color> {
    if status.attention.is_some() {
        return Some(theme.accent().step(200));
    }
    (status.unread == Some(Unread::Error)).then_some(theme.text.feedback.error.base)
}

/// A tab's unread marker jumps to full opacity; only its disappearance is animated.
#[derive(Clone, Copy, Debug)]
enum Marker {
    Hidden,
    Unread,
    Fading(Instant),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TabIndicator {
    marker: Marker,
    // The unread color is latched while fading.
    color: Color,
    spin_start: Option<u64>,
}

const MARKER_FADE: Duration = Duration::from_millis(180);

impl TabIndicator {
    pub(super) fn new(status: &Status, color: Color) -> Self {
        let marker = if Self::unread(status) { Marker::Unread } else { Marker::Hidden };
        Self { marker, color, spin_start: None }
    }

    fn unread(status: &Status) -> bool {
        status.unread.is_some() && !status.busy && status.attention.is_none()
    }

    pub(super) fn set(&mut self, status: &Status, color: Color, animations: bool, now: Instant) {
        if Self::unread(status) {
            self.color = color;
            self.marker = Marker::Unread;
        } else if status.busy || status.attention.is_some() || !animations {
            self.marker = Marker::Hidden;
        } else if matches!(self.marker, Marker::Unread) {
            self.marker = Marker::Fading(now);
        }
    }

    /// The spinner mounts on paint, not on intermediate status observations. Only elapsed panel ticks matter.
    pub(super) fn frame(&mut self, spinning: bool, ticks: u64) -> u64 {
        if !spinning {
            self.spin_start = None;
            return 0;
        }
        ticks.wrapping_sub(*self.spin_start.get_or_insert(ticks))
    }

    fn progress(&self, now: Instant) -> f64 {
        match self.marker {
            Marker::Hidden => 1.0,
            Marker::Unread => 0.0,
            Marker::Fading(started) => {
                (now.saturating_duration_since(started).as_secs_f64() / MARKER_FADE.as_secs_f64()).min(1.0)
            }
        }
    }

    pub(super) fn moving(&self, now: Instant) -> bool {
        matches!(self.marker, Marker::Fading(_)) && self.progress(now) < 1.0
    }

    /// The marker's color while it fades out, or `None` when it does not: it brightens toward `flash` over the
    /// first fifth, then dissolves into `background`.
    pub(super) fn color(&self, status: &Status, background: Color, flash: Color, now: Instant) -> Option<Color> {
        let p = self.progress(now);
        let opacity = 1.0 - p * p * (3.0 - 2.0 * p);
        if status.unread.is_some() || opacity <= 0.0 {
            return None;
        }
        let lift = (1.0 - (opacity - 0.8).abs() / 0.2).max(0.0);
        Some(tint(background, tint(self.color, flash, lift * 0.3), (opacity / 0.8).min(1.0)))
    }
}

pub(super) fn indicator<'a>(
    status: &Status,
    label: &'a str,
    idle: &'a str,
    numbers: bool,
    animations: bool,
    fading: bool,
    step: u64,
) -> (&'a str, bool) {
    let pending = status.busy || status.attention.is_some();
    let unread = status.unread.is_some() && !pending;
    let text = if numbers {
        label
    } else if status.attention == Some(Attention::Permission) {
        "!"
    } else if status.attention == Some(Attention::Question) {
        "?"
    } else if status.runs() {
        let frames = opencode_ui::motion::SPINNER_FRAMES;
        let frame = if animations { (step % frames.len() as u64) as usize } else { 0 };
        frames[frame]
    } else if label == "+" {
        "+"
    } else if status.unread.is_some() || fading {
        UNREAD_MARKER
    } else {
        idle
    };
    (text, unread)
}

pub(super) fn fade(color: Color, background: Color, index: usize, length: usize, leading: f64) -> Color {
    let step = |position: f64| {
        if position <= 0.0 { 0.0 } else { 0.2 + 0.72 * ((position - 1.0) / (FADE_WIDTH as f64 - 1.0).max(1.0)) }
    };
    // Narrow titles shorten both fades so they never overlap and the middle cell stays fully opaque.
    let width = FADE_WIDTH.min(length.saturating_sub(1) / 2);
    let start = if index < width { (FADE_WIDTH - index) as f64 } else { 0.0 };
    let end = if index >= length - width { index as f64 - (length as f64 - FADE_WIDTH as f64) + 1.0 } else { 0.0 };
    let opacity = (step(start) * leading).max(step(end));
    if opacity == 0.0 { color } else { tint(color, background, opacity) }
}

pub(super) fn take_width(text: &str, width: usize) -> impl Iterator<Item = char> + '_ {
    let mut used = 0;
    text.chars().take_while(move |character| {
        let next = char_width(*character);
        if used + next > width {
            return false;
        }
        used += next;
        true
    })
}

pub(super) fn paint_pulse(painter: &mut Painter<'_>, x: i32, y: i32, cells: Option<Vec<(Option<char>, Color, Color)>>) {
    for (column, (glyph, fg, bg)) in cells.into_iter().flatten().enumerate() {
        let (glyph, fg) = glyph.map_or((' ', Color::DEFAULT_FOREGROUND), |glyph| (glyph, fg));
        painter.cell(x + column as i32, y, glyph, Style::new().fg(fg).bg(bg));
    }
}

pub(super) fn draw_chars(
    painter: &mut Painter<'_>,
    x: i32,
    y: i32,
    characters: impl IntoIterator<Item = char>,
    style: impl Fn(usize) -> Style,
) {
    let mut column = x;
    let mut buffer = [0; 4];
    for (index, character) in characters.into_iter().enumerate() {
        painter.text(column, y, character.encode_utf8(&mut buffer), style(index));
        column += char_width(character) as i32;
    }
}

pub(super) fn char_width(character: char) -> usize {
    character.width().unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use opentui::prelude::Color;

    use super::{Status, TabIndicator, Unread, fade, indicator};

    const BG: Color = Color::rgb(30, 30, 30);
    const FLASH: Color = Color::rgb(238, 238, 238);
    const UNREAD: Color = Color::rgb(157, 124, 216);

    #[test]
    fn narrow_scrolling_titles_keep_the_middle_opaque() {
        let opaque = |length: usize, leading: f64| -> Vec<bool> {
            (0..length).map(|index| fade(FLASH, BG, index, length, leading) == FLASH).collect()
        };
        assert_eq!(opaque(5, 1.0), [false, false, true, false, false]);
        assert_eq!(opaque(6, 1.0), [false, false, true, true, false, false]);
        assert_eq!(opaque(7, 1.0), [false, false, false, true, false, false, false]);
        assert_eq!(opaque(8, 1.0), [false, false, false, true, true, false, false, false]);
        assert_eq!(fade(FLASH, BG, 0, 5, 1.0), fade(FLASH, BG, 0, 12, 1.0));
        assert_eq!(fade(FLASH, BG, 4, 5, 1.0), fade(FLASH, BG, 11, 12, 1.0));
        assert_eq!(opaque(12, 1.0), [false, false, false, false, true, true, true, true, false, false, false, false]);
        assert_eq!(opaque(12, 0.0), [true, true, true, true, true, true, true, true, false, false, false, false]);
    }

    fn unread() -> Status {
        Status { unread: Some(Unread::Activity), ..Status::default() }
    }

    #[test]
    fn a_viewed_marker_eases_out_over_180_ms_with_smoothstep() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut marker = TabIndicator::new(&unread(), UNREAD);
        marker.set(&unread(), UNREAD, true, start);
        assert_eq!(marker.color(&unread(), BG, FLASH, start), None, "an unread marker shows the unread color");
        marker.set(&Status::default(), UNREAD, true, start);
        assert_eq!(marker.color(&Status::default(), BG, FLASH, start), Some(UNREAD));
        assert!(marker.moving(at(100)));
        // smoothstep(0.5) = 0.5: half way at 90 ms, so the marker is a blend of background and unread color.
        let half = marker.color(&Status::default(), BG, FLASH, at(90)).unwrap();
        assert_eq!(half, opencode_ui::theme::tint(BG, UNREAD, 0.5 / 0.8));
        let (glyph, _) = indicator(&Status::default(), "1", "", false, true, true, 0);
        assert_eq!(glyph, "•", "a fading marker keeps its glyph");
        assert!(!marker.moving(at(180)));
        assert_eq!(marker.color(&Status::default(), BG, FLASH, at(180)), None, "gone after 180 ms");
        marker.set(&Status::default(), UNREAD, true, at(200));
        assert!(!marker.moving(at(201)));
    }

    #[test]
    fn a_spinner_is_mounted_on_paint_not_on_status_observation() {
        let mut tab = TabIndicator::new(&Status::default(), UNREAD);
        assert_eq!(tab.frame(true, u64::MAX - 1), 0);
        tab.set(&unread(), UNREAD, true, Instant::now());
        assert_eq!(tab.frame(true, 1), 3);
        assert_eq!(tab.frame(false, 2), 0);
        assert_eq!(tab.frame(true, 5), 0);
    }

    #[test]
    fn busy_or_animations_off_drop_the_marker_at_once() {
        let start = Instant::now();
        let mut marker = TabIndicator::new(&unread(), UNREAD);
        marker.set(&Status::default(), UNREAD, false, start);
        assert_eq!(marker.color(&Status::default(), BG, FLASH, start), None);
        let mut marker = TabIndicator::new(&unread(), UNREAD);
        marker.set(&Status { busy: true, ..unread() }, UNREAD, true, start);
        assert_eq!(marker.color(&Status::default(), BG, FLASH, start), None);
        let mut marker = TabIndicator::new(&Status::default(), UNREAD);
        marker.set(&Status::default(), UNREAD, true, start);
        assert!(!marker.moving(start) && marker.color(&Status::default(), BG, FLASH, start).is_none());
    }
}
