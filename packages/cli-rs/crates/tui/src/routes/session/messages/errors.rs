//! Transcript errors, usage-limit notices, retries, and free-limit prompt recovery.

use std::collections::HashMap;

use opencode_api::generated::{SessionMessageAssistant, SessionMessageAssistantRetry, SessionStructuredError};
use opencode_util::time::{self, Zone};

use super::list::Context;
use crate::dialogs::usage;
use crate::prelude::*;

const DAY_MS: f64 = 86_400_000.0;

pub fn message(error: &SessionStructuredError) -> String {
    if !error.message.is_empty() {
        return error.message.clone();
    }
    serde_json::to_string_pretty(error).unwrap_or_else(|_| "unknown error".to_owned())
}

const ERROR_PREFIX: &str = "Error: ";

fn prefixed_error(error: &SessionStructuredError) -> String {
    if error.message.is_empty() {
        return format!("{ERROR_PREFIX}{}", message(error));
    }
    let mut text = String::with_capacity(ERROR_PREFIX.len() + error.message.len());
    text.push_str(ERROR_PREFIX);
    text.push_str(&error.message);
    text
}

pub struct ExecutionError {
    root: View,
    text: Text,
}

impl ExecutionError {
    pub fn new(cx: &Context<'_>) -> Self {
        let text = Text::new(cx.app, "").fg(cx.theme.text.feedback.error.base);
        let root = View::new(cx.app).padding_edge(Edge::Left, 3).shrink(0.0).child(&text);
        Self { root, text }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        self.text.fg(cx.theme.text.feedback.error.base);
    }

    pub fn update(&self, message: &SessionMessageInfo) {
        if let SessionMessageInfo::Idle(idle) = message
            && let Some(error) = &idle.error
        {
            self.text.set_text(prefixed_error(error));
        }
    }
}

/// The step's diagnostic and optional retry line, independent of the turn footer.
pub struct StepError {
    root: View,
    notice: View,
    retry: Retry,
    rendered: RefCell<Option<Notice>>,
}

#[derive(Clone, Debug, PartialEq)]
enum Notice {
    None,
    Plain(String),
    FreeLimit(Option<String>),
    Limit(LimitNotice),
}

#[derive(Clone, Debug, PartialEq)]
struct LimitNotice {
    title: String,
    reset: Option<String>,
    key: String,
}

impl StepError {
    pub fn new(cx: &Context<'_>) -> Self {
        let notice = View::new(cx.app).column().visible(false);
        let retry = Retry::new(cx);
        let root = View::new(cx.app).column().shrink(0.0).child(&notice).child(retry.root());
        Self { root, notice, retry, rendered: RefCell::default() }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        self.retry.0.text.fg(cx.theme.text.feedback.warning.base);
        self.rendered.take();
    }

    pub fn update(&self, cx: &Context<'_>, message: &SessionMessageAssistant) {
        self.retry.update(message.retry.as_ref());
        let interrupted = message.error.as_ref().is_some_and(|error| error.message == "Step interrupted");
        let notice = match &message.error {
            Some(error) if !interrupted && message.retry.is_none() => {
                if error.r#type == "provider.free-limit" {
                    Notice::FreeLimit(free_limit_reset(
                        error.retry_after_ms.map(|delay| delay as f64),
                        message.time.completed.unwrap_or(message.time.created),
                        now(),
                    ))
                } else if let Some(limit) = limit_notice(cx, message, error) {
                    Notice::Limit(limit)
                } else {
                    if !error.message.is_empty()
                        && matches!(self.rendered.borrow().as_ref(), Some(Notice::Plain(previous))
                            if previous.strip_prefix(ERROR_PREFIX) == Some(error.message.as_str()))
                    {
                        return;
                    }
                    Notice::Plain(prefixed_error(error))
                }
            }
            _ => Notice::None,
        };
        if self.rendered.borrow().as_ref() == Some(&notice) {
            return;
        }
        let theme = cx.theme;
        let app = cx.app;
        let (muted, base) = (theme.text.muted, theme.text.base);
        self.notice.clear();
        self.notice.visible(notice != Notice::None);
        match &notice {
            Notice::None => {}
            Notice::Plain(text) => {
                self.notice.add(
                    &View::new(app)
                        .padding_edge(Edge::Left, 3)
                        .child(&Text::new(app, text.as_str()).fg(theme.text.feedback.error.base)),
                );
            }
            Notice::FreeLimit(reset) => {
                let first = match reset {
                    Some(reset) => format!("Лимит бесплатных запросов исчерпан. Сброс в {reset}."),
                    None => "Лимит бесплатных запросов исчерпан.".to_owned(),
                };
                let second = vec![
                    Span::styled("Сменить модель → ", Style::new().fg(muted)),
                    Span::styled("/models", Style::new().fg(base)),
                ];
                self.notice.add(
                    &View::new(app)
                        .column()
                        .padding_edge(Edge::Left, 3)
                        .child(&Text::new(app, first).fg(muted).wrap(WrapMode::Word))
                        .child(&Text::new(app, second).fg(muted).wrap(WrapMode::Word)),
                );
            }
            Notice::Limit(limit) => {
                let mut body = Vec::new();
                if let Some(reset) = &limit.reset {
                    body.push(Span::styled(format!("Сброс в {reset}. "), Style::new().fg(muted)));
                }
                body.push(Span::styled("Сменить модель → ", Style::new().fg(muted)));
                body.push(Span::styled(limit.key.clone(), Style::new().fg(base)));
                let view = View::new(app)
                    .column()
                    .margin_edge(Edge::Left, 2)
                    .border(BorderStyle::Heavy)
                    .border_sides(Sides::LEFT)
                    .border_color(theme.border.base)
                    .padding_edge(Edge::Left, 1)
                    .padding_edge(Edge::Top, 1)
                    .padding_edge(Edge::Bottom, 1)
                    .child(&Text::new(app, limit.title.as_str()).fg(base).wrap(WrapMode::Word))
                    .child(&Text::new(app, body).fg(muted).wrap(WrapMode::Word));
                self.notice.add(&view);
            }
        }
        *self.rendered.borrow_mut() = Some(notice);
    }
}

pub struct Retry(Rc<RetryInner>);

struct RetryInner {
    app: App,
    root: View,
    text: Text,
    retry: RefCell<Option<RetryDisplay>>,
    timer: Cell<Option<TimerId>>,
    this: Weak<RetryInner>,
}

/// Only the fields displayed by the countdown; raw response details stay in the transcript.
struct RetryDisplay {
    at: f64,
    attempt: i64,
    message: String,
}

impl Retry {
    fn new(cx: &Context<'_>) -> Self {
        let text = Text::new(cx.app, "").fg(cx.theme.text.feedback.warning.base);
        let root = View::new(cx.app).padding_edge(Edge::Left, 3).visible(false).child(&text);
        Self(Rc::new_cyclic(|this| RetryInner {
            app: cx.app.clone(),
            root,
            text,
            retry: RefCell::default(),
            timer: Cell::new(None),
            this: this.clone(),
        }))
    }

    fn root(&self) -> &View {
        &self.0.root
    }

    fn update(&self, retry: Option<&SessionMessageAssistantRetry>) {
        let same = match (self.0.retry.borrow().as_ref(), retry) {
            (Some(current), Some(next)) => {
                current.at == next.at && current.attempt == next.attempt && current.message == next.error.message
            }
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        *self.0.retry.borrow_mut() = retry.map(|retry| RetryDisplay {
            at: retry.at,
            attempt: retry.attempt,
            message: retry.error.message.clone(),
        });
        if let Some(timer) = self.0.timer.take() {
            self.0.app.cancel_timer(timer);
        }
        self.0.root.visible(retry.is_some());
        if self.0.render() > 0 {
            self.0.timer.set(Some(self.0.app.set_interval(
                Duration::from_secs(1),
                bind!(self.0.this, |inner, _| {
                    if inner.render() == 0
                        && let Some(timer) = inner.timer.take()
                    {
                        inner.app.cancel_timer(timer);
                    }
                }),
            )));
        }
    }
}

impl Drop for Retry {
    fn drop(&mut self) {
        if let Some(timer) = self.0.timer.take() {
            self.0.app.cancel_timer(timer);
        }
    }
}

impl RetryInner {
    fn render(&self) -> u64 {
        let Some((seconds, text)) = self.retry.borrow().as_ref().map(|retry| retry_text(retry, now())) else {
            return 0;
        };
        self.text.set_text(text);
        seconds
    }
}

fn retry_text(retry: &RetryDisplay, now: f64) -> (u64, String) {
    let seconds = ((retry.at - now) / 1000.0).ceil().max(0.0) as u64;
    let when = if seconds > 0 { format!("Retrying in {seconds}s") } else { "Retry due".to_owned() };
    (seconds, format!("⚠ {when} · attempt {} · {}", retry.attempt, retry.message))
}

/// Keep the provider's time window and offer the model picker available in
/// Proteus, regardless of which service produced the original refusal.
fn limit_notice(
    cx: &Context<'_>,
    message: &SessionMessageAssistant,
    error: &SessionStructuredError,
) -> Option<LimitNotice> {
    let title = match error.r#type.as_str() {
        "provider.go-limit" | "provider.budget-limit" => "Лимит запросов исчерпан".to_owned(),
        "provider.model-budget-limit" => format!("Исчерпан лимит модели {}", cx.model_name(&message.model)),
        "provider.go-access" => "Нет доступа к этой модели".to_owned(),
        _ if error.status == Some(402)
            && usage::served_by_console(cx.tui.local.provider(message.model.provider_id.as_str()).as_ref()) =>
        {
            "Недостаточно средств для запроса".to_owned()
        }
        _ => return None,
    };
    let reset = error
        .response
        .as_ref()
        .and_then(|response| refusal_reset(&response.body))
        .or_else(|| {
            retry_reset(
                error.retry_after_ms.map(|delay| delay as f64),
                message.time.completed.unwrap_or(message.time.created),
            )
        })
        .and_then(|at| reset_time(at, now()));
    let key = cx.keys.model_list.clone().unwrap_or_else(|| "/models".to_owned());
    Some(LimitNotice { title, reset, key })
}

pub fn free_limit_reset(delay: Option<f64>, base: f64, now: f64) -> Option<String> {
    let delay = delay.filter(|delay| delay.is_finite() && *delay >= 0.0 && *delay <= 7.0 * DAY_MS)?;
    reset_time(base + delay, now)
}

fn reset_time(at: f64, now: f64) -> Option<String> {
    let date = Zone::Local.at(at as i64)?;
    let today = Zone::Local.at(now as i64)?;
    let time = date.short_time();
    if date.date == today.date && at - now < DAY_MS {
        return Some(time);
    }
    Some(format!("{time} · {}", date.numeric_date()))
}

fn refusal_reset(body: &str) -> Option<f64> {
    let at = json_string(body, "resetsAt")?;
    time::parse_rfc3339(at).map(|at| at as f64)
}

/// `retryReset`: `retry-after` from `base`; nothing past 45 days, as a bad header.
fn retry_reset(delay: Option<f64>, base: f64) -> Option<f64> {
    let delay = delay.filter(|delay| delay.is_finite() && *delay >= 0.0 && *delay <= 45.0 * DAY_MS)?;
    Some(base + delay)
}

/// Extract the first string value for `key` from `body`.
fn json_string<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut rest = body;
    while let Some(at) = rest.find(&needle) {
        rest = &rest[at + needle.len()..];
        let value = rest.trim_start();
        let Some(value) = value.strip_prefix(':') else { continue };
        let Some(value) = value.trim_start().strip_prefix('"') else { continue };
        let end = value.find('"')?;
        if end > 0 {
            return Some(&value[..end]);
        }
    }
    None
}

pub fn now() -> f64 {
    time::now_ms() as f64
}

/// Restore a stopped prompt only for limits encountered live. A failure
/// already present when a message first appears belongs to history.
#[derive(Default)]
pub struct LimitWatch {
    /// Last fully checked visible prefix of this session, once the store has flushed.
    checked: Cell<Option<(u64, usize)>>,
    /// Assistant IDs first seen without an error, with whether their limit stop has already been handled.
    live: RefCell<HashMap<String, bool>>,
}

/// A limit stop to act on once the store is unlocked.
pub struct Stop {
    recalled: Rc<str>,
}

impl Stop {
    pub fn run(self, tui: &Tui) {
        let Some(textarea) = tui.textarea.borrow().clone() else { return };
        if textarea.text().trim().is_empty() {
            textarea.set_text(&self.recalled);
        }
    }
}

impl LimitWatch {
    pub fn forget_snapshot(&self) {
        self.checked.set(None);
    }

    /// New stops in the visible prefix. A repeated layout of a checked, flushed prefix has no new work.
    pub fn check(
        &self,
        messages: &[SessionMessageInfo],
        revision: Option<u64>,
        pending: &dyn Fn(&str) -> bool,
    ) -> Vec<Stop> {
        let snapshot = revision.map(|revision| (revision, messages.len()));
        if snapshot.is_some() && self.checked.get() == snapshot {
            return Vec::new();
        }
        self.checked.set(None);
        let mut learned = false;
        let mut unseen_failure = false;
        let mut stops = Vec::new();
        let mut searched = 0;
        let mut last_prompt = None;
        for (index, message) in messages.iter().enumerate() {
            let SessionMessageInfo::Assistant(assistant) = message else { continue };
            let Some(error) = &assistant.error else {
                let mut live = self.live.borrow_mut();
                if !live.contains_key(assistant.id.as_str()) {
                    live.insert(assistant.id.0.clone(), false);
                    learned = true;
                }
                continue;
            };
            if !matches!(error.r#type.as_str(), "provider.free-limit" | "provider.go-limit" | "provider.go-access") {
                continue;
            }
            {
                let mut live = self.live.borrow_mut();
                let Some(handled) = live.get_mut(assistant.id.as_str()) else {
                    unseen_failure = true;
                    continue;
                };
                if std::mem::replace(handled, true) {
                    continue;
                }
            }
            // The prompt that stopped: the last user message of the turn not still waiting in the inbox.
            // Reuse the first lookup for later failures in this same flush. Only search newly covered rows;
            // Shell and Idle override an earlier prompt even if there is no eligible prompt after them.
            last_prompt = messages[searched..index]
                .iter()
                .rev()
                .find_map(|item| match item {
                    SessionMessageInfo::Shell(_) | SessionMessageInfo::Idle(_) => Some(None),
                    SessionMessageInfo::User(user) if !pending(user.id.as_str()) => {
                        Some(Some(Rc::<str>::from(user.text.as_str())))
                    }
                    _ => None,
                })
                .unwrap_or(last_prompt);
            searched = index;
            if let Some(recalled) = &last_prompt {
                stops.push(Stop { recalled: Rc::clone(recalled) });
            }
        }
        // A later healthy duplicate can make an earlier, unseen failure eligible on the next check.
        // Only mark the snapshot checked when this pass cannot have deferred such a recovery.
        if !unseen_failure || !learned {
            self.checked.set(snapshot);
        }
        stops
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_revision_with_deferred_duplicate_still_restores_once() {
        use opencode_api::generated::{SessionMessageID, SessionMessageUser};

        let mut healthy = SessionMessageAssistant::default();
        healthy.id = SessionMessageID("asst_test".to_owned());
        let mut failed = healthy.clone();
        failed.error = Some(
            serde_json::from_value(serde_json::json!({"type": "provider.free-limit", "message": "limit"})).unwrap(),
        );
        let messages = [
            SessionMessageInfo::User(SessionMessageUser { text: "Continue here".to_owned(), ..Default::default() }),
            SessionMessageInfo::Assistant(failed),
            SessionMessageInfo::Assistant(healthy),
        ];
        let watch = LimitWatch::default();
        assert!(watch.check(&messages, Some(1), &|_| false).is_empty());
        let resumed = watch.check(&messages, Some(1), &|_| false);
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].recalled.as_ref(), "Continue here");
        assert!(watch.check(&messages, Some(1), &|_| false).is_empty());
    }

    #[test]
    fn free_limit_reset_drops_bad_delays() {
        assert_eq!(free_limit_reset(None, 0.0, 0.0), None);
        assert_eq!(free_limit_reset(Some(-1.0), 0.0, 0.0), None);
        assert_eq!(free_limit_reset(Some(8.0 * DAY_MS), 0.0, 0.0), None);
        let far = free_limit_reset(Some(2.0 * DAY_MS), 1_768_478_400_000.0, 1_768_478_400_000.0).unwrap();
        assert!(far.contains(" · "), "{far}");
        // `Locale.time` under Bun puts an ASCII space before AM/PM.
        assert!(far.contains(" AM") || far.contains(" PM"), "{far:?}");
    }

    /// The simulation clock reads `OPENCODE_DRIVE_NOW` once per process; set it in a child.
    #[test]
    fn screens_read_the_sim_clock() {
        const FIXED: f64 = 1_600_000_000_000.0;
        if std::env::var_os("OPENCODE_RS_CLOCK_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "routes::session::messages::errors::tests::screens_read_the_sim_clock"])
                .env("OPENCODE_RS_CLOCK_CHILD", "1")
                .env("OPENCODE_DRIVE_NOW", (FIXED as i64).to_string())
                .env("TZ", "UTC")
                .output()
                .unwrap();
            let (stdout, stderr) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
            return;
        }
        let rows = [
            ("the session list, open and stash dialogs", crate::dialogs::session_list::now_ms as fn() -> f64),
            ("the free-limit reset", now),
        ];
        for (screen, clock) in rows {
            assert!((clock() - FIXED).abs() < 60_000.0, "{screen}: {}", clock());
        }
        let reset = free_limit_reset(Some(60_000.0), FIXED, now()).unwrap();
        assert!(!reset.contains(" · "), "{reset}");
    }
}
