//! A hovered tab's overflowing title scrolls once around: `createMarquee` and `createTabMarquee`
//! (`component/session-tabs.tsx`) with `util/marquee.ts`. The rail and the strip each hold one, so at most one title
//! scrolls in each. It waits [`DELAY`], then steps a cell every [`INTERVAL`] on the app's shared animation clock, and
//! after one cycle it stops on the title's start until the pointer enters another tab. The leading edge fades in while
//! it scrolls. As in TypeScript the scroll runs with animations off too; only that fade jumps instead of easing.

use std::time::Instant;

use opentui::app::{AnimationTick, Tick, TimerId};
use unicode_width::UnicodeWidthStr;

use super::paint::{FADE_WIDTH, char_width, draw_chars, fade, take_width};
use crate::prelude::*;
use opencode_ui::theme::tint;

const DELAY: Duration = Duration::from_millis(600);
const INTERVAL: Duration = Duration::from_millis(80);
/// `tween({ duration: 0.25 })` of the leading fade.
const LEADING: Duration = Duration::from_millis(250);
const GAP: &str = " · ";

/// One marquee. Clones share it, so the timer and the ticks reach it without the widget.
#[derive(Clone, Default)]
pub struct Marquee(Rc<RefCell<State>>);

#[derive(Default)]
struct State {
    active: Option<String>,
    offset: usize,
    cycle: usize,
    animations: bool,
    delay: Option<TimerId>,
    scroll: Option<AnimationTick>,
    leading: Leading,
    leading_tick: Option<AnimationTick>,
}

/// `createAnimatable({ opacity: 0 }, tween)`, eased by smoothstep.
#[derive(Clone, Copy, Default)]
struct Leading {
    from: f64,
    target: f64,
    started: Option<Instant>,
}

impl Leading {
    fn progress(&self, now: Instant) -> Option<f64> {
        let started = self.started?;
        Some((now.saturating_duration_since(started).as_secs_f64() / LEADING.as_secs_f64()).min(1.0))
    }

    fn value(&self, now: Instant) -> f64 {
        self.progress(now).map_or(self.from, |p| self.from + (self.target - self.from) * p * p * (3.0 - 2.0 * p))
    }

    fn jump(value: f64) -> Self {
        Self { from: value, target: value, started: None }
    }
}

/// The same title cells in both layouts; the caller supplies the layout-specific glow.
pub(super) struct Title<'a> {
    parts: Parts<'a>,
    leading: f64,
    fades: bool,
}

enum Parts<'a> {
    Resting { text: &'a str, chars: usize },
    Scrolling(Vec<(char, bool)>),
}

impl Title<'_> {
    /// A resting, unshaded printable ASCII label has one style and one cell per byte. Record the borrowed title
    /// as text once, rather than constructing a separate native record for each glyph.
    pub(super) fn draw_uniform(
        &self,
        painter: &mut Painter<'_>,
        (x, y): (i32, i32),
        background: Color,
        bold: bool,
        foreground: Color,
    ) {
        if !self.fades
            && let Parts::Resting { text, .. } = &self.parts
            && text.len() > 1
            && text.bytes().all(|byte| byte == b' ' || byte.is_ascii_graphic())
        {
            let style = Style::new().fg(foreground);
            painter.text(x, y, text, if bold { style.bold() } else { style });
            return;
        }
        // Keep the old glyph-by-glyph renderer for fades, scrolling and non-printable or non-ASCII text.
        self.draw(painter, (x, y), background, bold, |_| foreground);
    }

    pub(super) fn draw(
        &self,
        painter: &mut Painter<'_>,
        (x, y): (i32, i32),
        background: Color,
        bold: bool,
        foreground: impl Fn(usize) -> Color,
    ) {
        let style = |index, length, separator| {
            let mut color = foreground(index);
            if self.fades {
                color = fade(color, background, index, length, self.leading);
            }
            if separator {
                color = tint(color, background, 0.55);
            }
            let style = Style::new().fg(color);
            if bold { style.bold() } else { style }
        };
        match &self.parts {
            Parts::Resting { text, chars } => {
                draw_chars(painter, x, y, text.chars(), |index| style(index, *chars, false));
            }
            Parts::Scrolling(parts) => {
                draw_chars(painter, x, y, parts.iter().map(|part| part.0), |index| {
                    style(index, parts.len(), parts[index].1)
                });
            }
        }
    }
}

impl Marquee {
    pub(super) fn title<'a>(&self, value: &'a str, width: usize, scrolling: bool, now: Instant) -> Title<'a> {
        if scrolling {
            let offset = self.offset();
            // The window and its trailing fade both need the same overflow decision.
            let overflowing = width != 0 && (offset != 0 || width > FADE_WIDTH) && overflows(value, width);
            return Title {
                parts: Parts::Scrolling(scrolling_parts(value, width, offset, overflowing)),
                leading: self.leading(now),
                fades: width > FADE_WIDTH && overflowing,
            };
        }

        let ascii = value.is_ascii();
        let (end, chars) = if ascii {
            let shown = value.len().min(width);
            (shown, shown)
        } else {
            // A resting label is a prefix; the explicit separator is only used by a scrolling label.
            take_width(value, width).fold((0, 0), |(bytes, chars), c| (bytes + c.len_utf8(), chars + 1))
        };
        // Each ASCII char consumes one cell in take_width, but the string width treats CRLF as one.
        let fades = width > FADE_WIDTH
            && if ascii && memchr::memchr(b'\r', value.as_bytes()).is_none() {
                value.len() > width
            } else {
                overflows(value, width)
            };
        Title { parts: Parts::Resting { text: &value[..end], chars }, leading: 0.0, fades }
    }

    pub(super) fn hover(
        &self,
        app: &App,
        session: Option<&str>,
        left: Option<&str>,
        titles: &RefCell<HashMap<String, (String, usize)>>,
        animations: impl FnOnce() -> bool,
    ) {
        match session.and_then(|id| titles.borrow().get(id).cloned().map(|title| (id, title))) {
            Some((id, (title, width))) => self.enter(app, id, &title, width, animations()),
            None => {
                if let Some(left) = left {
                    self.leave(app, left);
                }
            }
        }
    }

    /// The pointer is over `session`, whose `title` shows in `width` cells while hovered. A title that fits ends any
    /// scroll; the tab that already scrolls goes on.
    pub fn enter(&self, app: &App, session: &str, title: &str, width: usize, animations: bool) {
        if !overflows(title, width) {
            return self.reset(app);
        }
        if self.0.borrow().active.as_deref() == Some(session) {
            return;
        }
        self.clear(app);
        let weak = Rc::downgrade(&self.0);
        let delay = app.set_timeout(DELAY, move |cx| {
            let Some(state) = weak.upgrade() else { return };
            let marquee = Marquee(state);
            marquee.0.borrow_mut().delay = None;
            marquee.0.borrow_mut().offset = 1;
            marquee.animate_leading(cx.app(), 1.0);
            marquee.scroll(cx.app());
            cx.request_redraw();
        });
        let mut state = self.0.borrow_mut();
        state.cycle = cycle_width(title);
        state.active = Some(session.to_owned());
        state.offset = 0;
        state.animations = animations;
        state.leading = Leading::jump(0.0);
        state.leading_tick = None;
        state.delay = Some(delay);
    }

    /// The pointer left `session`: its scroll ends and the title shows from its start.
    pub fn leave(&self, app: &App, session: &str) {
        if self.0.borrow().active.as_deref() == Some(session) {
            self.reset(app);
        }
    }

    pub fn reset(&self, app: &App) {
        self.clear(app);
        let mut state = self.0.borrow_mut();
        state.active = None;
        state.offset = 0;
        state.leading = Leading::jump(0.0);
        state.leading_tick = None;
    }

    /// The session whose title the marquee owns, scrolling or waiting.
    pub fn active(&self) -> Option<String> {
        self.0.borrow().active.clone()
    }

    pub fn offset(&self) -> usize {
        self.0.borrow().offset
    }

    /// How far the leading edge fades, from 0 to 1.
    pub fn leading(&self, now: Instant) -> f64 {
        self.0.borrow().leading.value(now)
    }

    /// Stops the wait and the scroll; the offset and the leading fade stay.
    fn clear(&self, app: &App) {
        let (delay, scroll) = {
            let mut state = self.0.borrow_mut();
            (state.delay.take(), state.scroll.take())
        };
        if let Some(delay) = delay {
            app.cancel_timer(delay);
        }
        drop(scroll);
    }

    /// One cell a tick, `ticks` after a late frame, until the cycle ends.
    fn scroll(&self, app: &App) {
        let weak = Rc::downgrade(&self.0);
        let tick = app.on_animation_tick(1.0 / INTERVAL.as_secs_f64(), move |cx, tick: Tick| {
            let Some(state) = weak.upgrade() else { return };
            let marquee = Marquee(state);
            let (offset, cycle) = {
                let state = marquee.0.borrow();
                (state.offset, state.cycle)
            };
            let next = offset + tick.ticks as usize;
            if next < cycle {
                marquee.0.borrow_mut().offset = next;
            } else {
                marquee.clear(cx.app());
                marquee.animate_leading(cx.app(), 0.0);
                marquee.0.borrow_mut().offset = 0;
            }
            cx.request_redraw();
        });
        self.0.borrow_mut().scroll = Some(tick);
    }

    /// Eases the leading fade to `target`, at the app's frame rate, or jumps there with animations off.
    fn animate_leading(&self, app: &App, target: f64) {
        let now = app.now();
        let mut state = self.0.borrow_mut();
        if !state.animations {
            state.leading = Leading::jump(target);
            state.leading_tick = None;
            return;
        }
        let from = state.leading.value(now);
        state.leading =
            if from == target { Leading::jump(target) } else { Leading { from, target, started: Some(now) } };
        if state.leading.started.is_none() {
            state.leading_tick = None;
            return;
        }
        let weak = Rc::downgrade(&self.0);
        state.leading_tick = Some(app.on_animation_tick(60.0, move |cx, _| {
            let Some(state) = weak.upgrade() else { return };
            let done = state.borrow().leading.progress(cx.app().now()).is_none_or(|p| p >= 1.0);
            if done {
                drop(state.borrow_mut().leading_tick.take());
            }
            cx.request_redraw();
        }));
    }
}

fn cycle_width(value: &str) -> usize {
    // Keep one Unicode width calculation across the seam without copying the title.
    unicode_width::char_iter_width(value.chars().chain(GAP.chars()))
}

pub fn overflows(value: &str, width: usize) -> bool {
    value.width() > width
}

/// `marqueeTextParts`: the characters of `value` that show in `width` cells `offset` cells into its cycle, each with
/// whether it is the separator dot.
#[cfg(test)]
fn text_parts(value: &str, width: usize, offset: usize) -> Vec<(char, bool)> {
    scrolling_parts(value, width, offset, width != 0 && offset != 0 && overflows(value, width))
}

fn scrolling_parts(value: &str, width: usize, offset: usize, overflowing: bool) -> Vec<(char, bool)> {
    if width == 0 {
        return Vec::new();
    }
    if offset == 0 || !overflowing {
        return take_width(value, width).map(|character| (character, false)).collect();
    }
    // At most two laps, without materialising either copy of a long title.
    let lap = value.chars().map(|c| (c, false)).chain(GAP.chars().map(|c| (c, c == '·')));
    let mut parts = lap.clone().chain(lap);
    let cursor = offset % cycle_width(value);
    let mut used = 0;
    while used < cursor {
        let Some((character, _)) = parts.next() else { return Vec::new() };
        used += char_width(character);
    }
    let mut shown = 0;
    parts
        .take_while(|(character, _)| {
            shown += char_width(*character);
            shown <= width
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str, width: usize, offset: usize) -> String {
        text_parts(value, width, offset).into_iter().map(|(character, _)| character).collect()
    }

    #[test]
    fn cycle_width_matches_the_joined_title_for_unicode_sequences() {
        for title in ["", "العربية", "a\u{0301}", "🧑🏾‍💻", "x\r\ny", "🇺🇿", "ⵜ\u{2d7f}ⵜ", "界"]
        {
            assert_eq!(cycle_width(title), format!("{title}{GAP}").width(), "{title:?}");
        }
    }

    #[test]
    fn resting_titles_borrow_the_same_prefix_and_keep_string_width_for_fades() {
        let marquee = Marquee::default();
        let now = Instant::now();
        for value in ["", "plain title", "a\r\nb\r\nc", "\0\x7f\t\n", "日本語", "👩🏾‍💻 1️⃣", "e\u{301}f", "a\r\nx"]
        {
            for width in 0..20 {
                let title = marquee.title(value, width, false, now);
                let Parts::Resting { text, chars } = title.parts else {
                    panic!("resting title did not borrow its prefix")
                };
                let expected: String = take_width(value, width).collect();
                assert_eq!(text, expected, "{value:?} {width}");
                assert_eq!(text.as_ptr(), value.as_ptr());
                assert_eq!(chars, expected.chars().count());
                assert_eq!(title.fades, width > FADE_WIDTH && overflows(value, width));
            }
        }
    }

    #[test]
    fn uniform_title_matches_the_per_glyph_native_paint() {
        use opentui::app::HeadlessOptions;

        #[derive(Clone, Copy)]
        struct Label {
            value: &'static str,
            width: usize,
            scrolling: bool,
            x: i32,
            clipped: bool,
            bold: bool,
            color: Color,
            batched: bool,
        }

        impl Component for Label {
            fn paint(&self, painter: &mut Painter<'_>) {
                let background = Color::rgb(30, 40, 50);
                // A title paints over the tab's pulse/background. Compare every cell (including colors and
                // attributes), not just the visible characters.
                painter.fill(0, 0, painter.width(), painter.height(), background);
                painter.fill(5, 0, 5, 1, Color::rgb(70, 80, 90));
                painter.text(1, 0, "界", Style::new().fg(Color::WHITE));
                let marquee = Marquee::default();
                marquee.0.borrow_mut().offset = 2;
                let title = marquee.title(self.value, self.width, self.scrolling, Instant::now());
                let paint = |painter: &mut Painter<'_>| {
                    if self.batched {
                        title.draw_uniform(painter, (self.x, 0), background, self.bold, self.color);
                    } else {
                        title.draw(painter, (self.x, 0), background, self.bold, |_| self.color);
                    }
                };
                if self.clipped {
                    painter.clip(3, 0, 12, 1, paint);
                } else {
                    paint(painter);
                }
            }
        }

        let app = App::headless(HeadlessOptions { width: 28, height: 2, ..HeadlessOptions::default() }).unwrap();
        let label = Custom::new(
            &app,
            Label {
                value: "",
                width: 0,
                scrolling: false,
                x: 0,
                clipped: false,
                bold: false,
                color: Color::WHITE,
                batched: false,
            },
        )
        .width(24)
        .height(1);
        app.root().add(&label);
        for opacity in [1.0, 0.5] {
            let label = label.opacity(opacity);
            for value in [
                "",
                "A",
                "    ",
                "A long session",
                "  A & B  ",
                "abc123!?",
                "a\r\nb",
                "a\t\x1b",
                "界",
                "e\u{301}f",
                "👩🏾‍💻",
            ] {
                for (width, scrolling, x, clipped) in [
                    (0, false, 0, false),
                    (2, false, 0, false),
                    (4, false, 0, false),
                    (5, false, 0, false),
                    (24, false, 0, false),
                    (24, false, 2, false),
                    (24, false, -2, false),
                    (24, false, 20, false),
                    (24, false, 0, true),
                    (24, false, 2, true),
                    (24, true, 0, false),
                ] {
                    for (bold, color) in [(false, Color::rgb(220, 30, 70)), (true, Color::rgba(120, 200, 50, 128))] {
                        label.update(|label| {
                            *label = Label { value, width, scrolling, x, clipped, bold, color, batched: false }
                        });
                        let expected = app.capture().unwrap();
                        label.update(|label| label.batched = true);
                        assert_eq!(
                            app.capture().unwrap(),
                            expected,
                            "{value:?} width={width} scrolling={scrolling} x={x} clipped={clipped} opacity={opacity} bold={bold}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ascii_scrolling_title_preserves_window_and_separator_at_every_offset() {
        let marquee = Marquee::default();
        let now = Instant::now();
        for value in [
            "Investigate transcript paging and terminal startup",
            "some tabs\tinclude newlines\n, DEL \x7f and ctrl \x1a",
            "CRLF\r\nis still a fallback",
            "actual title dot · versus the separator dot",
        ] {
            for width in 0..=value.len() + 1 {
                for offset in (0..=value.len() + 3).chain([usize::MAX]) {
                    marquee.0.borrow_mut().offset = offset;
                    let title = marquee.title(value, width, true, now);
                    let Parts::Scrolling(parts) = title.parts else { panic!("expected scrolling parts") };
                    assert_eq!(parts, text_parts(value, width, offset), "{value:?}, {width}, {offset}");
                    assert_eq!(title.fades, width > FADE_WIDTH && overflows(value, width));
                }
            }
        }
    }

    // The cases of TS's `test/util/marquee.test.ts`.
    #[test]
    fn marquee_text_follows_typescript() {
        assert_eq!(text("Short", 10, 8), "Short");
        assert!(!overflows("Exact fit", 9));
        assert!(overflows("Exact fit", 8));
        let title = "A long session title";
        assert_eq!(text(title, 8, 0), "A long s");
        assert_eq!(text(title, 8, 2), "long ses");
        assert_eq!(text(title, 8, 15), "title · ");
        assert_eq!(text(title, 8, 20), " · A lon");
        assert_eq!(text(title, 8, cycle_width(title) - 3), " · A lon");
        assert_eq!(text(title, 8, cycle_width(title)), "A long s");
        let parts = text_parts("A · title", 6, 7);
        assert_eq!(parts, [('l', false), ('e', false), (' ', false), ('·', true), (' ', false), ('A', false)]);
        assert_eq!(text_parts("A · title", 6, 2)[0], ('·', false));
        let frame = text("Plan 🧭 the release", 8, 5);
        assert_eq!(frame, "🧭 the r");
        assert!(frame.width() <= 8);
    }
}
