//! A short-lived Kitty overlay for a direct terminal. The native transcript
//! remains authoritative for wheel speed, focus, layout and the final text.
//! No timers, captures, raster work, or graphics output while at rest.
#[allow(unsafe_code)]
mod capture;
mod graphics;
mod raster;

use crate::prelude::*;
use opentui::{
    native::{CapabilityFlags, Multiplexer},
    widget::{ScrollCause, WeakWidget},
};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Grid {
    x: u32,
    y: u32,
    cols: u32,
    rows: u32,
    w: u32,
    h: u32,
}

#[derive(Clone)]
struct Viewport {
    scroll: WeakWidget,
    header: WeakWidget,
    content: WeakWidget,
}

impl Viewport {
    fn can_move(&self, top: i32, direction: i32) -> bool {
        let Some(content) = self.content.upgrade() else { return false };
        let Some(viewport) = content.parent() else { return false };
        // A sticky label clips the overlay, not the ScrollBox's viewport.
        can_scroll(top, direction, content.rect().height, viewport.rect().height)
    }
}

fn can_scroll(top: i32, direction: i32, content: f32, viewport: f32) -> bool {
    let limit = (content - viewport).max(0.).floor() as i32;
    limit > 0 && ((direction < 0 && top > 0) || (direction > 0 && top < limit))
}

impl Grid {
    fn read(tui: &Tui, widget: &Viewport) -> Option<Self> {
        let config = tui.config();
        if tui.dialogs.is_open()
            || tui.tabs.blurred()
            || tui.plugin_overlays.is_visible()
            || tui.media.viewer_open()
            || tui.media.pip_open()
            || !config.info.kitty_smooth_scroll()
            || !opencode_ui::motion::enabled(config.info.animations)
        {
            return None;
        }
        let session = tui.app.session();
        let caps = session.capabilities().ok()?;
        if !caps.flags.contains(CapabilityFlags::KITTY_GRAPHICS) || caps.multiplexer == Multiplexer::Tmux {
            return None;
        }
        let (pixels_x, pixels_y) = session.resolution()?;
        let (columns, lines) = tui.app.size();
        let (columns, lines) = (u32::from(columns), u32::from(lines));
        if columns == 0 || lines == 0 || pixels_x % columns != 0 || pixels_y % lines != 0 {
            return None;
        }
        let panel = widget.scroll.upgrade()?;
        if !panel.is_shown() {
            return None;
        }
        let rect = panel.rect();
        let sticky = u32::from(widget.header.upgrade()?.is_shown());
        let bar = u32::from(config.info.session.as_ref().and_then(|s| s.scrollbar).unwrap_or(false));
        if rect.screen_x < 0.0 || rect.screen_y < 0.0 {
            return None;
        }
        let grid = Self {
            x: rect.screen_x as u32,
            y: rect.screen_y as u32 + sticky,
            cols: (rect.width as u32).checked_sub(bar)?,
            rows: (rect.height as u32).checked_sub(sticky)?,
            w: pixels_x / columns,
            h: pixels_y / lines,
        };
        if !(4..=48).contains(&grid.w)
            || !(8..=96).contains(&grid.h)
            || grid.cols == 0
            || grid.rows < 3
            || grid.x.saturating_add(grid.cols) > columns
            || grid.y.saturating_add(grid.rows) > lines
            || u64::from(grid.width()) * u64::from(grid.height()) > 6_000_000
        {
            return None;
        }
        Some(grid)
    }
    fn width(self) -> u32 {
        self.cols * self.w
    }
    fn height(self) -> u32 {
        self.rows * self.h
    }
    fn rect(self) -> (u32, u32, u32, u32) {
        (self.x, self.y, self.cols, self.rows)
    }
}

struct Motion {
    grid: Grid,
    route: Rc<crate::routes::Route>,
    sampled: Option<Instant>,
    glide: Glide,
    target: i32,
    shown: i32,
    refresh: bool,
    layer: graphics::Layer,
}

#[derive(Default)]
struct State {
    last_top: i32,
    raster: Option<(u32, u32, raster::Raster)>,
    active: Option<Motion>,
    scheduled: bool,
    waiting: Vec<MouseEvent>,
    replaying: bool,
    holding: bool,
    gesture: u64,
}

/// Critically damped motion towards the scroll box's current row. Keep
/// position and velocity between notches, including several wheel events
/// delivered before the next paint. A reversal brakes immediately.
#[derive(Default)]
struct Glide {
    y: f64,
    velocity: f64,
}

impl Glide {
    fn advance(&mut self, end: i32, elapsed: Duration, holding: bool) -> i32 {
        let to_go = f64::from(end) - self.y;
        let direction = to_go.signum();
        let remaining = to_go.abs();
        let rate = if holding { 50. } else { 40. };
        let t = elapsed.as_secs_f64();
        // Limit the carried speed on reversal or when a shorter target
        // arrives so the interpolation never crosses the requested row.
        let speed = (self.velocity * direction).clamp(0., remaining * rate);
        let change = rate * remaining - speed;
        let decay = (-rate * t).exp();
        self.y = f64::from(end) - direction * (remaining + change * t) * decay;
        self.velocity = direction * (speed + rate * change * t) * decay;
        self.y.round() as i32
    }
}

impl State {
    fn cover(&mut self, tui: &Tui, grid: Grid) -> Option<()> {
        let session = tui.app.session();
        if !matches!(&self.raster,Some((w,h,_)) if (*w,*h)==(grid.w,grid.h)) {
            self.raster = Some((grid.w, grid.h, raster::Raster::new(grid.w as usize, grid.h as usize)?));
        }
        let raster = &mut self.raster.as_mut()?.2;
        if self.active.as_ref().is_some_and(|m| m.grid != grid) {
            self.active = None;
        }
        if self.active.is_none() {
            let old = capture::capture(&tui.app, grid.rect())?;
            let mut layer = graphics::Layer::new(session, grid);
            layer.extend(0, 0, old, raster)?;
            layer.paint(0)?;
            self.active = Some(Motion {
                grid,
                route: tui.route(),
                layer,
                sampled: None,
                glide: Glide::default(),
                target: 0,
                shown: 0,
                refresh: true,
            });
        }
        Some(())
    }
    fn wheel(&mut self, grid: Grid, delta: i32) -> Option<()> {
        if delta == 0 || delta.unsigned_abs() >= grid.rows {
            return None;
        }
        let motion = self.active.as_mut()?;
        if motion.grid != grid {
            return None;
        }
        motion.target = motion.target.checked_add(delta)?;
        let distance = motion.target.checked_mul(grid.h as i32)?.checked_sub(motion.shown)?;
        if distance.unsigned_abs() >= grid.height() {
            return None;
        }
        motion.sampled.get_or_insert_with(Instant::now);
        motion.refresh = true;
        Some(())
    }

    fn tick(&mut self, tui: &Tui, widget: &Viewport) -> Option<()> {
        let motion = self.active.as_mut()?;
        let grid = Grid::read(tui, widget)?;
        if grid != motion.grid || tui.route() != motion.route {
            return None;
        }
        let end = motion.target * grid.h as i32;
        let last = motion.sampled.as_mut()?;
        let now = Instant::now();
        // Slow captures must not turn into a burst of skipped frames.
        let elapsed = now.duration_since(*last).min(Duration::from_millis(34));
        *last = now;
        if motion.refresh && tui.app.session().renderer_state().ok()?.frame_pending {
            return Some(());
        }
        let y = motion.glide.advance(end, elapsed, self.holding);
        if y == end {
            return None;
        }
        if motion.refresh {
            let rows = capture::capture(&tui.app, grid.rect())?;
            motion.layer.extend(motion.shown, motion.target, rows, &mut self.raster.as_mut()?.2)?;
            motion.refresh = false;
        }
        if y != motion.shown {
            motion.layer.paint(y)?;
            motion.shown = y;
        }
        Some(())
    }
}

fn schedule(tui: &Tui, state: Rc<RefCell<State>>, widget: Viewport, first: bool) {
    if state.borrow().scheduled {
        return;
    }
    state.borrow_mut().scheduled = true;
    let weak = tui.weak();
    // Start the motion promptly. Following placements should run no faster
    // than the native UI. Interpolation follows elapsed time, not tick count.
    let delay = if first {
        Duration::from_millis(10)
    } else {
        Duration::from_secs(1) / tui.app.options().max_fps.clamp(1, 120)
    };
    tui.app.set_timeout(delay, move |_| {
        let Some(tui) = weak.upgrade() else {
            return;
        };
        let mut data = state.borrow_mut();
        data.scheduled = false;
        if data.tick(&tui, &widget).is_none() {
            data.active = None;
            return;
        }
        drop(data);
        schedule(&tui, state, widget, false);
    });
}

pub(in crate::routes::session) fn install(
    tui: &Tui,
    scroll: &ScrollBox,
    fixed_header: &View,
    status: &View,
    step: impl Fn(&Tui, i32) + 'static,
) {
    if tui.app.is_headless()
        || std::env::var("TERM").as_deref() != Ok("xterm-kitty")
        || std::env::var("PROTEUS_TUI_PIXEL_SCROLL").as_deref() == Ok("0")
    {
        super::middle_scroll::install(tui, scroll, status, step, |_| {});
        return;
    }
    raster::warm();
    let weak = tui.weak();
    let widget = Viewport {
        scroll: scroll.downgrade(),
        header: fixed_header.downgrade(),
        content: scroll.content_view().downgrade(),
    };
    let state = Rc::new(RefCell::new(State { last_top: scroll.scroll_position().1 as i32, ..State::default() }));
    {
        let step = Rc::new(step);
        let activated = state.clone();
        let state = state.clone();
        let widget = widget.clone();
        super::middle_scroll::install(
            tui,
            scroll,
            status,
            move |tui, rows| {
                let mut inner = state.borrow_mut();
                if inner.active.is_none()
                    && widget.can_move(inner.last_top, rows)
                    && let Some(grid) = Grid::read(tui, &widget)
                    && inner.cover(tui, grid).is_some()
                {
                    let gesture = inner.gesture;
                    drop(inner);
                    let state = state.clone();
                    let step = step.clone();
                    let weak = tui.weak();
                    let widget = widget.clone();
                    tui.app.set_timeout(Duration::from_millis(22), move |_| {
                        let Some(tui) = weak.upgrade() else { return };
                        {
                            let data = state.borrow();
                            if data.gesture != gesture || !data.holding {
                                return;
                            }
                        }
                        step(&tui, rows);
                        schedule(&tui, state, widget, true);
                    });
                } else {
                    drop(inner);
                    step(tui, rows);
                }
            },
            move |held| {
                let mut data = activated.borrow_mut();
                data.gesture = data.gesture.wrapping_add(1);
                // Cancel a priming timer on a change of direction, but
                // retain a moving overlay so it reverses from the shown pixel.
                if !held || !data.holding || data.active.as_ref().is_some_and(|m| m.sampled.is_none()) {
                    data.active = None;
                }
                data.holding = held;
            },
        );
    }
    // In direct Kitty a terminal grid update can be visible a frame before
    // its first graphic. Prime the current viewport, then hand the original
    // wheel events back to ScrollBox so its edge and speed rules still apply.
    {
        let state = state.clone();
        let weak = weak.clone();
        let widget = widget.clone();
        scroll.on_mouse(move |cx, event| {
            if !matches!(event.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
                || event.modifiers.contains(Modifiers::SHIFT)
                || cx.is_default_prevented()
            {
                return;
            }
            let Some(tui) = weak.upgrade() else {
                return;
            };
            let mut inner = state.borrow_mut();
            if inner.replaying || (inner.waiting.is_empty() && inner.active.is_some()) {
                return;
            }
            let Some(grid) = Grid::read(&tui, &widget) else {
                return;
            };
            if inner.waiting.is_empty() {
                let direction = if event.kind == MouseEventKind::ScrollUp { -1 } else { 1 };
                if !widget.can_move(inner.last_top, direction) || inner.cover(&tui, grid).is_none() {
                    return;
                }
                let weak = weak.clone();
                let state = state.clone();
                let widget = widget.clone();
                cx.set_timeout(Duration::from_millis(22), move |_| {
                    let Some(tui) = weak.upgrade() else {
                        return;
                    };
                    let events = {
                        let mut inner = state.borrow_mut();
                        let events = std::mem::take(&mut inner.waiting);
                        if Grid::read(&tui, &widget) != Some(grid)
                            || !inner.active.as_ref().is_some_and(|motion| motion.route == tui.route())
                        {
                            inner.active = None;
                            return;
                        }
                        inner.replaying = true;
                        events
                    };
                    for event in events {
                        tui.app.dispatch(Event::Mouse(event));
                    }
                    state.borrow_mut().replaying = false;
                    let state = state.clone();
                    tui.app.set_timeout(Duration::from_millis(60), move |_| {
                        let mut inner = state.borrow_mut();
                        if !inner.scheduled && inner.waiting.is_empty() {
                            inner.active = None;
                        }
                    });
                });
            }
            if inner.waiting.len() < 80 {
                inner.waiting.push(*event);
                cx.prevent_default();
                cx.stop_propagation();
            }
        });
    }
    scroll.on_scroll(move |_, event| {
        let Some(tui) = weak.upgrade() else {
            return;
        };
        let mut data = state.borrow_mut();
        let top = event.position.1 as i32;
        let delta = top.saturating_sub(data.last_top);
        data.last_top = top;
        let manual = event.cause == ScrollCause::Wheel
            || (data.holding && event.cause == ScrollCause::Program && delta.unsigned_abs() <= 2);
        // Repeated edge events and horizontal-only changes must not
        // discard an in-flight glide to the last reachable row.
        if manual && delta == 0 {
            return;
        }
        if !manual || Grid::read(&tui, &widget).and_then(|grid| data.wheel(grid, delta)).is_none() {
            data.active = None;
            return;
        }
        drop(data);
        schedule(&tui, state.clone(), widget.clone(), true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_prime_for_motion_inside_the_actual_viewport() {
        for direction in [-1, 1] {
            assert!(!can_scroll(0, direction, 18., 32.));
            assert!(!can_scroll(0, direction, 32., 32.));
            assert!(can_scroll(4, direction, 67., 32.));
        }
        assert!(!can_scroll(0, -1, 67., 32.));
        assert!(can_scroll(0, 1, 67., 32.));
        assert!(!can_scroll(35, 1, 67., 32.));
        assert!(can_scroll(35, -1, 67., 32.));
    }

    #[test]
    fn a_wheel_notch_reaches_the_same_row_without_jumping_a_whole_cell() {
        for end in [-63, 63] {
            let mut glide = Glide::default();
            let mut pixels = vec![0];
            for _ in 0..15 {
                pixels.push(glide.advance(end, Duration::from_micros(16667), false));
            }
            assert_eq!(pixels.last(), Some(&end));
            for pair in pixels.windows(2) {
                let delta = (pair[1] - pair[0]) * end.signum();
                assert!((0..21).contains(&delta), "{pixels:?}");
            }
            assert!(pixels.iter().filter(|&&y| y % 21 != 0).count() >= 6);
        }
    }

    #[test]
    fn a_burst_retains_velocity_and_reverses_without_overshoot() {
        let frame = Duration::from_millis(16);
        let mut glide = Glide::default();
        let a = glide.advance(63, frame, false);
        let b = glide.advance(63, frame, false);
        let c = glide.advance(126, frame, false);
        assert!(c - b > a && a > 0);
        let mut last = c;
        for _ in 0..20 {
            let y = glide.advance(-21, frame, false);
            assert!((-21..=last).contains(&y));
            last = y;
        }
        assert_eq!(last, -21);
    }

    #[test]
    fn a_held_gesture_keeps_up_and_ends_at_a_whole_row() {
        let mut glide = Glide::default();
        for step in 0..128 {
            let target = (step / 2 + 1) * 21;
            let y = glide.advance(target, Duration::from_millis(17), true);
            assert!((0..=32).contains(&(target - y)), "{step}: {target} - {y}");
        }
        assert_eq!(glide.advance(64 * 21, Duration::from_millis(300), true), 64 * 21);
    }
}
