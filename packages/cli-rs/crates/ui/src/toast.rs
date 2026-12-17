//! Shows one toast at a time. Hover pauses its timer.

use crate::bind;
use crate::theme::{Theme, ThemeError};
use opentui::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

pub const DEFAULT_DURATION: Duration = Duration::from_millis(5000);
/// The plugins' toasts that may wait behind the host's ([`Toasts::show_behind_kept`]).
pub const PLUGIN_WAITING: usize = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Variant {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

/// A toast's action: `› label`, run when the toast is clicked.
#[derive(Clone)]
pub struct ToastAction {
    pub label: String,
    pub run: Rc<dyn Fn()>,
}

/// `ToastOptions`; `duration` is [`DEFAULT_DURATION`] unless set.
#[derive(Clone, Default)]
pub struct ToastOptions {
    pub title: Option<String>,
    pub message: String,
    pub variant: Variant,
    pub duration: Option<Duration>,
    pub action: Option<ToastAction>,
    /// Keep the host notice visible for its full duration; a plugin toast waits behind it.
    pub keep: bool,
}

impl ToastOptions {
    pub fn new(variant: Variant, message: impl Into<String>) -> Self {
        Self { variant, message: message.into(), ..Self::default() }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn duration(mut self, duration: Duration) -> Self {
        self.duration = Some(duration);
        self
    }

    pub fn keep(mut self) -> Self {
        self.keep = true;
        self
    }

    pub fn action(mut self, label: impl Into<String>, run: impl Fn() + 'static) -> Self {
        self.action = Some(ToastAction { label: label.into(), run: Rc::new(run) });
        self
    }

    fn length(&self) -> Duration {
        self.duration.unwrap_or(DEFAULT_DURATION)
    }
}

#[derive(Clone, Copy)]
enum Clock {
    Idle,
    Running { id: TimerId, started: Instant, duration: Duration },
    Paused(Duration),
}

struct Inner {
    app: App,
    theme: RefCell<Theme>,
    parent: View,
    /// Mounted together: the toast and its `+N more` line.
    surface: RefCell<Option<(View, Text)>>,
    current: RefCell<Option<ToastOptions>>,
    /// TS's queue: the toasts shown while one is paused.
    queue: RefCell<VecDeque<ToastOptions>>,
    /// Host notices have priority over queued plugin toasts.
    waiting: RefCell<VecDeque<ToastOptions>>,
    clock: Cell<Clock>,
    hovered: Cell<bool>,
}

/// The toast queue and its view. Cloning is cheap.
#[derive(Clone)]
pub struct Toasts(Rc<Inner>);

impl Toasts {
    /// Creates the toasts. A toast floats over the top right of `parent`; the TUI uses the app's main box, which
    /// sits beneath the dialog host.
    pub fn new(app: &App, theme: Theme, parent: &View) -> Self {
        let toasts = Self(Rc::new(Inner {
            app: app.clone(),
            theme: RefCell::new(theme),
            parent: parent.clone(),
            surface: RefCell::new(None),
            current: RefCell::new(None),
            queue: RefCell::new(VecDeque::new()),
            waiting: RefCell::new(VecDeque::new()),
            clock: Cell::new(Clock::Idle),
            hovered: Cell::new(false),
        }));
        // TS sizes the toast by `useTerminalDimensions()`.
        app.on_resize(bind!(toasts.0, |inner, _cx, width, _| {
            if let Some((surface, _)) = inner.surface.borrow().as_ref() {
                surface.max_width(max_width(width));
            }
        }));
        toasts
    }

    pub fn set_theme(&self, theme: Theme) {
        *self.0.theme.borrow_mut() = theme;
        self.paint();
    }

    /// Shows a toast now, or queues it while one is paused or others wait.
    pub fn show(&self, options: ToastOptions) {
        if self.0.current.borrow().is_some() && (self.paused() || !self.0.queue.borrow().is_empty()) {
            self.0.queue.borrow_mut().push_back(options);
            return self.more();
        }
        self.present(Some(options));
    }

    /// A plugin's toast: [`Toasts::show`], but it waits while the toast on screen is kept or others wait, behind every
    /// toast of the host. Of the plugins' toasts that wait the oldest goes when a [`PLUGIN_WAITING`]th more comes.
    pub fn show_behind_kept(&self, options: ToastOptions) {
        let current = self.0.current.borrow().as_ref().map(|current| current.keep);
        let held = self.paused() || !self.0.queue.borrow().is_empty() || !self.0.waiting.borrow().is_empty();
        if current == Some(true) || current.is_some() && held {
            let mut waiting = self.0.waiting.borrow_mut();
            if waiting.len() == PLUGIN_WAITING {
                waiting.pop_front();
                log::warn!("a plugin's toast that waited was dropped: {PLUGIN_WAITING} more came behind it");
            }
            waiting.push_back(options);
            drop(waiting);
            return self.more();
        }
        self.present(Some(options));
    }

    fn present(&self, options: Option<ToastOptions>) {
        let duration = options.as_ref().map(ToastOptions::length);
        *self.0.current.borrow_mut() = options;
        match duration {
            None => self.0.clock.set(Clock::Idle),
            Some(duration) if self.paused() => self.0.clock.set(Clock::Paused(duration)),
            Some(duration) => self.start(duration),
        }
        self.paint();
    }

    /// TS keeps the surface mounted and updates `+N more`; a new surface would drop a selection on it.
    fn more(&self) {
        if let Some((_, more)) = self.0.surface.borrow().as_ref() {
            more.set_text(format!("+{} more", self.pending())).visible(true);
        }
    }

    /// `toast.error`: an error toast with the message.
    pub fn error(&self, message: impl Into<String>) {
        self.show(ToastOptions::new(Variant::Error, message));
    }

    /// The theme error toast: `Failed to load theme: {name}`.
    pub fn theme_error(&self, error: ThemeError) {
        self.show(
            ToastOptions::new(Variant::Error, error.message).title(format!("Failed to load theme: {}", error.name)),
        );
    }

    /// Hides the current toast and shows the next queued one: the host's first, then the plugins'.
    pub fn dismiss(&self) {
        self.clear_timer();
        let next = self.0.queue.borrow_mut().pop_front().or_else(|| self.0.waiting.borrow_mut().pop_front());
        self.present(next);
    }

    fn paused(&self) -> bool {
        matches!(self.0.clock.get(), Clock::Paused(_))
    }

    /// Stops the timer, keeping the time left.
    pub fn pause(&self) {
        if let Clock::Running { id, started, duration } = self.0.clock.get() {
            let elapsed = self.0.app.now().saturating_duration_since(started);
            self.0.clock.set(Clock::Paused(duration.saturating_sub(elapsed)));
            self.0.app.cancel_timer(id);
        }
    }

    pub fn resume(&self) {
        if let Clock::Paused(remaining) = self.0.clock.get() {
            self.start(remaining);
        }
    }

    /// Dismisses the toast and runs its action, as a click does.
    pub fn activate(&self) {
        let action = self.0.current.borrow().as_ref().and_then(|toast| toast.action.clone());
        self.dismiss();
        if let Some(action) = action {
            (action.run)();
        }
    }

    pub fn current(&self) -> Option<ToastOptions> {
        self.0.current.borrow().clone()
    }

    /// How many toasts wait behind the current one.
    pub fn pending(&self) -> usize {
        self.0.queue.borrow().len() + self.0.waiting.borrow().len()
    }

    fn start(&self, duration: Duration) {
        self.clear_timer();
        let started = self.0.app.now();
        let id = self.0.app.set_timeout(
            duration,
            bind!(self.0, |inner, _cx| {
                let toasts = Toasts(inner);
                // This timer has fired, not been cancelled. Keep a pending pause across the handoff.
                if !toasts.paused() {
                    toasts.0.clock.set(Clock::Idle);
                }
                toasts.dismiss();
            }),
        );
        self.0.clock.set(Clock::Running { id, started, duration });
    }

    fn clear_timer(&self) {
        if let Clock::Running { id, .. } = self.0.clock.get() {
            self.0.clock.set(Clock::Idle);
            self.0.app.cancel_timer(id);
        }
    }

    fn paint(&self) {
        if let Some((old, _)) = self.0.surface.borrow_mut().take() {
            old.detach();
        }
        let current = self.0.current.borrow().clone();
        let Some(toast) = current else { return };
        let (surface, more) = surface(self, &toast, self.pending());
        self.0.parent.add(&surface);
        *self.0.surface.borrow_mut() = Some((surface, more));
    }
}

// `maxWidth={Math.min(60, dimensions().width - 6)}`.
fn max_width(width: u16) -> i32 {
    60.min(i32::from(width) - 6)
}

// `ToastSurface`, and its `+N more` line.
fn surface(toasts: &Toasts, toast: &ToastOptions, pending: usize) -> (View, Text) {
    let app = &toasts.0.app;
    let theme = toasts.0.theme.borrow().clone();
    let hovered = toasts.0.hovered.get();
    let width = app.size().0;
    let feedback = &theme.text.feedback;
    let border = match toast.variant {
        Variant::Info => feedback.info.base,
        Variant::Success => feedback.success.base,
        Variant::Warning => feedback.warning.base,
        Variant::Error => feedback.error.base,
    };
    let affordance = Text::new(
        app,
        match &toast.action {
            Some(action) => format!("› {}", action.label),
            None => "x".to_owned(),
        },
    )
    .shrink(0.0)
    .margin_edge(Edge::Left, 2)
    .wrap(WrapMode::None);
    let has_action = toast.action.is_some();
    let restyle = move |affordance: &Text, theme: &Theme, hovered: bool| {
        affordance
            .fg(if hovered { theme.text.action.primary.base } else { theme.text.muted })
            .attributes(if hovered && has_action { Attributes::BOLD } else { Attributes::NONE });
    };
    restyle(&affordance, &theme, hovered);
    let body = View::new(app).width(Length::percent(100.0)).padding_x(2).padding_y(1).bg(theme.background.raised.high);
    match &toast.title {
        None => {
            body.add(
                &View::new(app)
                    .row()
                    .width(Length::percent(100.0))
                    .child(
                        &Text::new(app, toast.message.as_str())
                            .fg(theme.text.base)
                            .wrap(WrapMode::Word)
                            .grow(1.0)
                            .basis(Length::Auto),
                    )
                    .child(&affordance),
            );
        }
        Some(title) => {
            body.add(
                &View::new(app)
                    .row()
                    .width(Length::percent(100.0))
                    .margin_edge(Edge::Bottom, 1)
                    .child(&Text::new(app, title.as_str()).bold().fg(theme.text.base))
                    .child(&View::new(app).grow(1.0).basis(Length::Auto))
                    .child(&affordance),
            );
            body.add(
                &Text::new(app, toast.message.as_str())
                    .fg(theme.text.base)
                    .wrap(WrapMode::Word)
                    .width(Length::percent(100.0)),
            );
        }
    }
    let more = Text::new(app, format!("+{pending} more")).fg(theme.text.muted).margin_edge(Edge::Top, 1);
    body.add(&more.visible(pending > 0));
    let surface = View::new(app)
        .absolute()
        .position(Edge::Top, 1)
        .position(Edge::Right, 2)
        .max_width(max_width(width))
        .justify(Justify::Center)
        .align_items(Align::Start)
        .border(BorderStyle::Heavy)
        .border_sides(Sides::LEFT | Sides::RIGHT)
        .border_color(border)
        .child(&body);
    let weak: Weak<Inner> = Rc::downgrade(&toasts.0);
    // Restyled in place: a new surface would drop a text selection that a press on the toast has started.
    surface.on_hover(bind!(weak, |inner, _cx, over| {
        inner.hovered.set(over);
        restyle(&affordance, &inner.theme.borrow(), over);
        let toasts = Toasts(inner);
        if over {
            toasts.pause();
        } else {
            toasts.resume();
        }
    }));
    let weak: Weak<Inner> = Rc::downgrade(&toasts.0);
    surface.mouse_pointer(MousePointer::POINTER).on_mouse(move |_cx, event| {
        if !matches!(event.kind, MouseEventKind::Up(_)) {
            return;
        }
        let Some(inner) = weak.upgrade() else { return };
        if inner.app.selected_text().is_some_and(|text| !text.is_empty()) {
            return;
        }
        let app = inner.app.clone();
        let toasts = Toasts(inner);
        app.defer(move |_cx| toasts.activate());
    });
    (surface, more)
}
