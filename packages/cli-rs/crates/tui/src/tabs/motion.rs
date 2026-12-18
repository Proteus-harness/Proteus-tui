//! Owns per-widget animation state and subscriptions for both session tab layouts.

use std::time::Instant;

use opentui::app::{AnimationTick, Tick};

use super::NEW_TAB;
use super::paint::{TabIndicator, feedback};
use super::pulse::{self, Pulse};
use crate::prelude::*;

#[derive(Default)]
pub(super) struct Motion<K> {
    pub(super) pulses: RefCell<HashMap<K, Pulse>>,
    pub(super) indicators: RefCell<HashMap<String, TabIndicator>>,
    spin_ticks: Cell<u64>,
    spin: RefCell<Option<AnimationTick>>,
    pulse: RefCell<Option<AnimationTick>>,
}

impl<K: 'static> Motion<K> {
    /// Unmount the tabs. Their ticks park while the widget is hidden; its next paint keeps or drops them.
    pub(super) fn forget(&self) {
        self.pulses.borrow_mut().clear();
        self.indicators.borrow_mut().clear();
    }

    pub(super) fn fading(&self, now: Instant) -> bool {
        self.indicators.borrow().values().any(|marker| marker.moving(now))
    }

    /// Observe status outside paint too: a marker cleared by session.view still fades out.
    pub(super) fn observe(&self, tui: &Tui) {
        let theme = tui.page();
        let animations = opencode_ui::motion::enabled(tui.config().info.animations);
        let now = tui.app.now();
        let mut markers = self.indicators.borrow_mut();
        for (session, marker) in markers.iter_mut().filter(|(session, _)| *session != NEW_TAB) {
            let status = tui.tabs.status(tui, session);
            marker.set(&status, feedback(&status, &theme).unwrap_or(theme.accent().step(200)), animations, now);
        }
        Self::wake_markers(tui, &markers, now);
    }

    pub(super) fn wake_markers(tui: &Tui, markers: &HashMap<String, TabIndicator>, now: Instant) {
        if markers.values().any(|marker| marker.moving(now)) {
            crate::frame::wake_markers(tui);
        }
    }

    pub(super) fn spin_ticks(&self) -> u64 {
        self.spin_ticks.get()
    }
}

impl<K: Eq + std::hash::Hash + 'static> Motion<K> {
    /// Each widget keeps its own clock. Weak access through the frame avoids retaining a removed widget.
    pub(super) fn animate<T: Component>(
        &self,
        tui: &Tui,
        spin: bool,
        live: bool,
        widget: fn(&Tui) -> &Custom<T>,
        motion: fn(&T) -> &Self,
    ) {
        hold(&self.spin, spin, || {
            widget(tui).on_animation_tick(
                1.0 / opencode_ui::motion::SPINNER_INTERVAL.as_secs_f64(),
                bind!(tui.weak(), |tui, _, tick: Tick| {
                    widget(&tui).with(|component| {
                        let clock = &motion(component).spin_ticks;
                        clock.set(clock.get().wrapping_add(tick.ticks));
                    });
                }),
            )
        });
        hold(&self.pulse, live, || {
            widget(tui).on_animation_tick(
                pulse::FPS,
                bind!(tui.weak(), |tui, _, tick: Tick| {
                    widget(&tui).update(|component| {
                        motion(component).pulses.borrow_mut().values_mut().for_each(|pulse| pulse.advance(tick.elapsed));
                    });
                }),
            )
        });
    }
}

fn hold(handle: &RefCell<Option<AnimationTick>>, wanted: bool, start: impl FnOnce() -> AnimationTick) {
    if !wanted {
        drop(handle.take());
    } else if handle.borrow().is_none() {
        *handle.borrow_mut() = Some(start());
    }
}
