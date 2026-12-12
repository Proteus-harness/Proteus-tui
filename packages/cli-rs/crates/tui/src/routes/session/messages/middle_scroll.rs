//! Hold the middle mouse button in the transcript and steer with vertical distance.
//! The transcript controls own row movement, pagination and the scroll animation.

use std::time::Instant;

use opentui::widget::WeakWidget;

use crate::prelude::*;

// Leave at least one display frame per row. Kitty may spend 22 ms priming
// the graphic layer, so leave one more frame before the second move.
const MIN_GAP: Duration = Duration::from_millis(21);
const FIRST_GAP: Duration = Duration::from_millis(40);
const START_DELAY: Duration = Duration::from_millis(36);
const NEAR_RATE: f64 = 1.25;
const FULL_DISTANCE: u16 = 28;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pace {
    row: i32,
    gap: Duration,
}

impl Pace {
    fn at(origin: u16, y: u16, lines: u16) -> Option<Self> {
        let offset = i32::from(y) - i32::from(origin);
        // A terminal reports whole cells. Leave one row on either side for hand jitter.
        let distance = origin.abs_diff(y);
        if distance < 2 {
            return None;
        }
        // Use the same scale in both directions. If neither edge is 28 rows
        // away, use the farther edge, keeping fine control in very short windows.
        let below = lines.saturating_sub(1).saturating_sub(origin);
        let reach = origin.max(below).clamp(16, FULL_DISTANCE);
        let t = f64::from(distance.min(reach) - 2) / f64::from(reach - 2);
        // Preserve the single-row nudge at the edge of the dead zone, then
        // gain speed early enough to travel a page with a wrist movement.
        let rate = NEAR_RATE + (1.0 / MIN_GAP.as_secs_f64() - NEAR_RATE) * t * (0.62 + 0.38 * t);
        Some(Self { row: offset.signum(), gap: Duration::from_secs_f64(1.0 / rate).max(MIN_GAP) })
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Starting,
    FirstRow,
    Running,
}

/// A continuous move in one direction. Keep its clock when only speed changes,
/// so a stream of pointer reports cannot postpone a step indefinitely.
struct Run {
    pace: Pace,
    phase: Phase,
    since: Instant,
}

impl Run {
    fn new(pace: Pace, now: Instant) -> Self {
        Self { pace, phase: Phase::Starting, since: now }
    }

    fn delay(&self, now: Instant) -> Duration {
        let interval = match self.phase {
            Phase::Starting => self.pace.gap.min(START_DELAY),
            Phase::FirstRow => self.pace.gap.max(FIRST_GAP),
            Phase::Running => self.pace.gap,
        };
        interval.saturating_sub(now.saturating_duration_since(self.since))
    }

    fn step(&mut self, now: Instant) {
        self.phase = match self.phase {
            Phase::Starting => Phase::FirstRow,
            Phase::FirstRow | Phase::Running => Phase::Running,
        };
        // A slow frame must never produce a burst of catch-up steps.
        self.since = now;
    }
}

struct Hold {
    route: Rc<Route>,
    sidebar_shown: bool,
    origin: (u16, u16),
    run: Option<Run>,
    timer: Option<TimerId>,
    handlers: [HandlerId; 5],
    _settings: Disposer,
}

struct Controller {
    tui: Weak<Tui>,
    scroll: WeakWidget,
    indicator: Indicator,
    hold: RefCell<Option<Hold>>,
    step: Box<dyn Fn(&Tui, i32)>,
    active: Box<dyn Fn(bool)>,
}

/// The history hint and jump button stay right-aligned at their usual positions.
/// They have priority if the status row is too narrow for both them and the arrow.
struct Indicator {
    arrow: Text,
    labels: Vec<WeakWidget>,
}

impl Indicator {
    fn new(app: &App, status: &View) -> Self {
        let labels = status.children().into_iter().map(|label| label.downgrade()).collect();
        let arrow = Text::new(app, "▲▼")
            .absolute()
            .position(Edge::Left, 0)
            .position(Edge::Top, 0)
            .width(2)
            .height(1)
            .selectable(false)
            .visible(false);
        status.add(&arrow);
        Self { arrow, labels }
    }

    fn fit(&self) {
        let Some(status) = self.arrow.parent() else { return };
        let rect = status.rect();
        let clear = rect.width >= 2.0
            && self
                .labels
                .iter()
                .filter_map(WeakWidget::upgrade)
                .all(|label| !label.is_visible() || label.rect().screen_x >= rect.screen_x + 2.0);
        if self.arrow.is_visible() != clear {
            self.arrow.visible(clear);
        }
    }
}

/// Both callbacks should capture their owners weakly. The scroll box owns the
/// controller, and global handlers and the one pending timer only borrow it.
pub(in crate::routes::session) fn install(
    tui: &Tui,
    scroll: &ScrollBox,
    status: &View,
    step: impl Fn(&Tui, i32) + 'static,
    active: impl Fn(bool) + 'static,
) {
    let controller = Rc::new(Controller {
        tui: tui.weak(),
        scroll: scroll.downgrade(),
        indicator: Indicator::new(&tui.app, status),
        hold: RefCell::default(),
        step: Box::new(step),
        active: Box::new(active),
    });
    scroll.on_mouse(move |cx, event| {
        if event.kind == MouseEventKind::Down(MouseButton::Middle)
            && !cx.is_default_prevented()
            && event.modifiers.without_locks() == Modifiers::NONE
        {
            if let Some(tui) = controller.tui.upgrade()
                && controller.begin(&tui, (event.x, event.y))
            {
                crate::frame::pointer::seen(&tui, event);
                cx.prevent_default();
                cx.stop_propagation();
            }
        } else {
            controller.report(cx, event);
        }
    });
}

fn owns_cell(app: &App, scroll: &WeakWidget, (x, y): (u16, u16)) -> bool {
    let Some(scroll) = scroll.upgrade() else { return false };
    // is_shown() alone would accept a detached widget with a pending layout callback.
    scroll.is_shown()
        && scroll.rect().contains(f64::from(x), f64::from(y))
        && std::iter::successors(Some(scroll), |widget| widget.parent())
            .last()
            .is_some_and(|root| root.id() == app.root().id())
}

fn mouse_enabled(tui: &Tui) -> bool {
    let config = tui.config();
    config.mouse && config.info.middle_button_scroll()
}

impl Controller {
    fn enabled(&self, tui: &Tui, origin: (u16, u16)) -> bool {
        if !mouse_enabled(tui)
            || tui.app.is_quitting()
            || tui.tabs.blurred()
            || tui.dialogs.is_open()
            || tui.plugin_overlays.is_visible()
            || tui.media.viewer_open()
            || tui.media.pip_open()
            || !crate::frame::session_interactive(tui)
            || tui
                .prompt
                .current
                .borrow()
                .upgrade()
                .is_some_and(|p| p.autocomplete.get().is_some_and(|menu| menu.visible().is_some()))
        {
            return false;
        }
        owns_cell(&tui.app, &self.scroll, origin)
    }

    fn begin(self: &Rc<Self>, tui: &Tui, origin: (u16, u16)) -> bool {
        self.stop();
        let route = tui.route();
        if !matches!(&*route, Route::Session { .. }) || tui.app.is_selecting() || !self.enabled(tui, origin) {
            return false;
        }
        // OpenTUI captures the pressed descendant for drag and release, even
        // outside the box. If pagination unmounts that row, follow unconsumed
        // events at the app too, but never start a gesture there.
        let mouse = tui.app.on_mouse(bind!(self, |this, cx, event| this.report(cx, event)));
        let focus = tui.app.on_terminal_focus(bind!(self, |this, _, focused| if !focused {
            this.stop()
        }));
        let resize = tui.app.on_resize(bind!(self, |this, _, _, _| this.stop()));
        let key = tui.app.on_key_capture(bind!(self, |this, _, _| this.stop()));
        let layout = tui.app.on_layout_changed(bind!(self, |this, _, _, _| {
            if this.current().is_none() {
                this.stop();
            } else {
                this.indicator.fit();
            }
        }));
        let settings = tui.settings.subscribe(bind!(self, |this, tui| {
            if !mouse_enabled(tui) {
                this.stop();
            }
        }));
        self.hold.replace(Some(Hold {
            route,
            sidebar_shown: tui.frame.sidebar_shown(),
            origin,
            run: None,
            timer: None,
            handlers: [mouse, focus, resize, key, layout],
            _settings: settings,
        }));
        self.indicator.arrow.set_text("▲▼").fg(tui.page().text.feedback.info.base);
        self.indicator.fit();
        true
    }

    fn current(&self) -> Option<Rc<Tui>> {
        let tui = self.tui.upgrade()?;
        let hold = self.hold.borrow();
        let hold = hold.as_ref()?;
        // A remounted route with the same session ID is a different gesture owner.
        // On narrow terminals the sidebar covers the transcript without opening a dialog.
        (Rc::ptr_eq(&hold.route, &tui.route())
            && hold.sidebar_shown == tui.frame.sidebar_shown()
            && self.enabled(&tui, hold.origin))
        .then_some(tui)
    }

    fn report(self: &Rc<Self>, cx: &mut Cx<'_>, event: &MouseEvent) {
        if self.hold.borrow().is_none() {
            return;
        }
        match event.kind {
            MouseEventKind::Drag(MouseButton::Middle) => {
                let Some(tui) = self.current() else { return self.stop() };
                self.steer(&tui, event.y);
            }
            MouseEventKind::Up(MouseButton::Middle) => self.stop(),
            // Unpressed motion or another button means capture was lost.
            // Leave that input (including ordinary wheel events) to its owner.
            _ => return self.stop(),
        }
        if let Some(tui) = self.tui.upgrade() {
            crate::frame::pointer::seen(&tui, event);
        }
        cx.prevent_default();
        cx.stop_propagation();
    }

    fn steer(self: &Rc<Self>, tui: &Tui, y: u16) {
        let mut hold = self.hold.borrow_mut();
        let Some(hold) = hold.as_mut() else { return };
        let pace = Pace::at(hold.origin.1, y, tui.app.size().1);
        let previous = hold.run.as_ref().map(|run| run.pace);
        if pace == previous {
            return;
        }
        if let Some(timer) = hold.timer.take() {
            tui.app.cancel_timer(timer);
        }
        let Some(pace) = pace else {
            hold.run = None;
            self.indicator.arrow.set_text("▲▼");
            // Cancel a row still waiting for the graphics overlay, too.
            (self.active)(false);
            return;
        };
        let now = tui.app.now();
        let run = match hold.run.take() {
            Some(mut run) if run.pace.row == pace.row => {
                run.pace = pace;
                run
            }
            _ => {
                self.indicator.arrow.set_text(if pace.row < 0 { "▲" } else { "▼" });
                // A reversal starts a new direction even without an intervening
                // neutral event. Invalidate any delayed step of the old one.
                (self.active)(true);
                Run::new(pace, now)
            }
        };
        hold.timer = Some(self.schedule(tui, run.delay(now)));
        hold.run = Some(run);
    }

    fn schedule(self: &Rc<Self>, tui: &Tui, delay: Duration) -> TimerId {
        let weak = Rc::downgrade(self);
        tui.app.set_timeout(delay, move |_| {
            let Some(this) = weak.upgrade() else { return };
            let Some(tui) = this.current() else { return this.stop() };
            let row = {
                let mut hold = this.hold.borrow_mut();
                let Some(hold) = hold.as_mut() else { return };
                let Some(run) = &mut hold.run else { return };
                let now = tui.app.now();
                run.step(now);
                hold.timer = Some(this.schedule(&tui, run.delay(now)));
                run.pace.row
            };
            (this.step)(&tui, row);
        })
    }

    fn stop(&self) {
        let Some(hold) = self.hold.take() else { return };
        if let Some(tui) = self.tui.upgrade() {
            if let Some(timer) = hold.timer {
                tui.app.cancel_timer(timer);
            }
            for handler in hold.handlers {
                tui.app.remove_handler(handler);
            }
        }
        self.indicator.arrow.visible(false);
        if hold.run.is_some() {
            (self.active)(false);
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arrow_never_displaces_or_overlaps_a_status_label() {
        let app = opentui::testing::TestApp::new(50, 4);
        let hint = Text::new(&app, "Loading");
        let row = View::new(&app).row().height(1).width(30).justify(Justify::End).child(&hint);
        app.root().add(&row);
        let indicator = Indicator::new(&app, &row);
        app.render();
        let x = hint.rect().screen_x;
        indicator.fit();
        app.render();
        assert!(indicator.arrow.is_visible());
        assert_eq!(indicator.arrow.rect().screen_x, row.rect().screen_x);
        assert_eq!(hint.rect().screen_x, x);
        row.width(7);
        app.render();
        indicator.fit();
        assert!(!indicator.arrow.is_visible());
        assert!(app.text().contains("Loading"));
    }

    #[test]
    fn only_a_live_transcript_owns_the_press_even_if_its_last_frame_is_still_visible() {
        let app = opentui::testing::TestApp::new(50, 12);
        let pane = View::new(&app).width(30).height(8);
        let scroll = ScrollBox::new(&app).width(30).height(8);
        pane.add(&scroll);
        app.root().add(&pane);
        app.render();
        let widget = scroll.downgrade();
        assert!(owns_cell(&app, &widget, (3, 4)));
        assert!(!owns_cell(&app, &widget, (30, 4)));
        assert!(!owns_cell(&app, &widget, (3, 8)));
        pane.visible(false);
        assert!(!owns_cell(&app, &widget, (3, 4)));
        pane.visible(true);
        pane.detach();
        assert!(!owns_cell(&app, &widget, (3, 4)));
    }

    #[test]
    fn a_row_of_jitter_in_either_direction_schedules_nothing() {
        for y in 7..=9 {
            assert_eq!(Pace::at(8, y, 20), None);
        }
        assert_eq!(Pace::at(0, 0, 1), None);
        assert_eq!(Pace::at(u16::MAX, u16::MAX - 1, u16::MAX), None);
    }

    #[test]
    fn symmetric_acceleration_rises_until_the_far_edge_or_twenty_eight_rows() {
        for (origin, lines, reach) in [(100u16, 201u16, 28u16), (14, 39, 24), (20, 34, 20), (8, 17, 16)] {
            let mut last = Duration::from_secs(1);
            for distance in 2..=origin.max(lines - origin - 1) {
                let y = if distance <= origin { origin - distance } else { origin + distance };
                let pace = Pace::at(origin, y, lines).unwrap();
                assert_eq!(pace.row, if y > origin { 1 } else { -1 });
                assert!(pace.gap >= MIN_GAP && pace.gap <= last);
                if distance <= reach {
                    assert!(pace.gap < last, "{origin} {lines} {distance}");
                }
                if distance <= origin && origin + distance < lines {
                    let down = Pace::at(origin, origin + distance, lines).unwrap();
                    assert_eq!(down.gap, pace.gap);
                    assert_eq!(down.row, 1);
                }
                assert_eq!(pace.gap == MIN_GAP, distance >= reach);
                last = pace.gap;
            }
        }
        assert_eq!(Pace::at(0, u16::MAX, u16::MAX).unwrap().gap, MIN_GAP);
        assert_eq!(Pace::at(u16::MAX, 0, u16::MAX).unwrap().gap, MIN_GAP);
    }

    #[test]
    fn a_short_throw_remains_precise_and_big_movements_keep_accelerating() {
        let gap = |rows: u16| Pace::at(30, 30 + rows, 61).unwrap().gap;
        assert_eq!(gap(2), Duration::from_millis(800));
        assert!((Duration::from_millis(230)..Duration::from_millis(340)).contains(&gap(4)));
        assert!((Duration::from_millis(45)..Duration::from_millis(65)).contains(&gap(14)));
        assert!(gap(22) > gap(26) && gap(26) > gap(28));
        assert!(gap(28) >= Duration::from_secs(1) / 60);
    }

    #[test]
    fn steering_keeps_progress_without_bursting_after_a_late_tick() {
        let now = Instant::now();
        let fast = Pace::at(30, 60, 61).unwrap();
        let mut run = Run::new(Pace::at(30, 32, 61).unwrap(), now);
        assert_eq!(run.delay(now), START_DELAY);
        let elapsed = Duration::from_millis(10);
        run.pace = fast;
        assert_eq!(run.delay(now + elapsed), MIN_GAP - elapsed);
        let first = now + MIN_GAP;
        run.step(first);
        assert_eq!(run.delay(first), FIRST_GAP);
        let late = first + Duration::from_secs(2);
        assert_eq!(run.delay(late), Duration::ZERO);
        run.step(late);
        assert_eq!(run.delay(late), MIN_GAP);
    }
}
