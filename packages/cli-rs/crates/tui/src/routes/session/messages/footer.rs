//! Assistant footer, token usage, and throughput.

use opencode_api::generated::{
    ModelRef, SessionInfoOutcome, SessionMessageAssistant, SessionMessageAssistantContentItem,
    SessionMessageAssistantFinish,
};
use opencode_store::MessageKey;
use opencode_ui::locale::{duration, titlecase};

use super::list::{Context, Switch, settled};

use crate::prelude::*;

pub struct Footer {
    root: View,
    line: Text,
    rendered: RefCell<Vec<Span<'static>>>,
}

impl Footer {
    pub fn new(cx: &Context<'_>) -> Self {
        let line = Text::new(cx.app, "").wrap(WrapMode::Word);
        let root = View::new(cx.app).shrink(0.0).padding_edge(Edge::Left, 3).child(&line);
        Self { root, line, rendered: RefCell::default() }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        self.line.fg(cx.theme.text.base);
        self.rendered.take();
    }

    /// The execution was stopped before the first assistant step arrived.
    pub(super) fn interrupted(&self, cx: &Context<'_>) {
        self.rendered.take();
        self.line.set_text(vec![Span::styled("interrupted", Style::new().fg(cx.theme.text.muted))]);
    }

    pub fn update(&self, cx: &Context<'_>, message: &SessionMessageAssistant) {
        let theme = cx.theme;
        let muted = Style::new().fg(theme.text.muted);
        let index = cx.lookup.key(message.id.as_str()).and_then(|key| cx.lookup.position(key));
        let interrupted = message.error.as_ref().is_some_and(|error| error.message == "Step interrupted")
            || index.is_some_and(|at| interrupted_after(&cx.lookup.visible[at + 1..]));
        let metrics =
            TurnMetrics { messages: cx.lookup.visible, index, legacy: cx.legacy, input: std::cell::OnceCell::new() };
        let duration = metrics.duration(message);
        let width = cx.width;
        let agent = if message.error.is_some() { theme.text.muted } else { cx.agent_color(message.agent.as_str()) };
        let mut spans = vec![Span::styled(titlecase(message.agent.as_str()), Style::new().fg(agent))];
        if width >= 28 {
            spans.push(Span::styled(format!(" · {}", cx.model_name(&message.model)), muted));
        }
        if duration > 0.0 && !(28..36).contains(&width) {
            spans.push(Span::styled(format!(" · {}", self::duration(duration)), muted));
        }
        if cx.tps
            && let Some(value) = metrics.tokens_per_second()
        {
            spans.push(Span::styled(format!(" · {value:.1} tok/s"), muted));
        }
        if interrupted {
            spans.push(Span::styled(" · interrupted", muted));
        }
        if *self.rendered.borrow() != spans {
            *self.rendered.borrow_mut() = spans.clone();
            self.line.set_text(spans);
        }
    }
}

/// An execution can be interrupted after a successful step, e.g. while a
/// tool is running. That outcome lives on the idle marker alone.
fn interrupted_after(messages: &[SessionMessageInfo]) -> bool {
    for message in messages {
        match message {
            SessionMessageInfo::Idle(idle) => return idle.outcome == SessionInfoOutcome::Interrupted,
            SessionMessageInfo::Assistant(_) | SessionMessageInfo::User(_) => break,
            _ => {}
        }
    }
    false
}

pub struct TurnUsage(Rc<UsageInner>);

struct UsageInner {
    app: App,
    theme: Live,
    root: View,
    summary: Text,
    table: View,
    steps: RefCell<Vec<Step>>,
    expanded: Switch,
    hover: Cell<bool>,
    verbose: Cell<bool>,
}

#[derive(Clone, Debug, PartialEq)]
struct Step {
    finish: String,
    tools: Vec<(String, String)>,
    new_tokens: f64,
    cached: f64,
    total: f64,
    reuse_drop: Option<f64>,
}

/// The cache reads of a turn's last step and its model, to spot a cache bust in the next turn.
#[derive(Clone, Debug, PartialEq)]
pub struct CacheUsage {
    pub read: f64,
    pub model: ModelRef,
}

impl CacheUsage {
    pub fn of(message: &SessionMessageAssistant) -> Self {
        Self { read: message.tokens.as_ref().map_or(0.0, |tokens| tokens.cache.read), model: message.model.clone() }
    }
}

impl TurnUsage {
    pub fn new(cx: &Context<'_>) -> Self {
        let summary = Text::new(cx.app, "").fg(cx.theme.text.muted).wrap(WrapMode::None);
        let header = View::new(cx.app).row().child(&summary);
        let table = View::new(cx.app).column().visible(false);
        let root = View::new(cx.app).column().padding_edge(Edge::Left, 3).shrink(0.0).child(&header).child(&table);
        let inner = Rc::new(UsageInner {
            app: cx.app.clone(),
            theme: cx.tui.live_theme(),
            root,
            summary,
            table,
            steps: RefCell::default(),
            expanded: cx.toggles.switch(),
            hover: Cell::new(false),
            verbose: Cell::new(false),
        });
        header.mouse_pointer(MousePointer::POINTER).on_click(bind!(inner, |inner, _, _| {
            inner.expanded.flip();
            inner.render();
        }));
        header.on_hover(bind!(inner, |inner, _, hovered| inner.set_hover(hovered)));
        inner.render();
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn restyle(&self) {
        self.0.render();
    }

    pub fn update(&self, cx: &Context<'_>, messages: &[MessageKey], previous: Option<&CacheUsage>) {
        if let Some(first) = messages.first().and_then(|key| cx.message(*key)) {
            self.0.expanded.key(format!("usage {}", first.id()));
        }
        let donated = cx.verbose_tokens
            && self.0.verbose.get()
            && self.0.steps.borrow().iter().flat_map(|step| &step.tools).any(|(_, summary)| summary.len() >= 64 * 1024);
        let assistants = messages.iter().filter_map(|key| cx.assistant(*key));
        let (steps, same) = if donated {
            build_steps::<true>(assistants, previous, cx.verbose_tokens, self.0.steps.take())
        } else {
            build_steps::<false>(assistants, previous, cx.verbose_tokens, Vec::new())
        };
        if donated && same {
            *self.0.steps.borrow_mut() = steps;
            return;
        }
        if !donated && *self.0.steps.borrow() == steps && self.0.verbose.get() == cx.verbose_tokens {
            return;
        }
        self.0.verbose.set(cx.verbose_tokens);
        *self.0.steps.borrow_mut() = steps;
        self.0.render();
    }
}

impl UsageInner {
    fn set_hover(&self, hovered: bool) {
        if self.hover.replace(hovered) != hovered {
            // Pointer movement changes the summary color, not the expanded table.
            self.summary.fg(self.summary_color(&self.theme.get()));
        }
    }

    fn summary_color(&self, theme: &Theme) -> Color {
        if self.hover.get() { theme.text.base } else { theme.text.muted }
    }

    fn render(&self) {
        let steps = self.steps.borrow();
        self.root.visible(!steps.is_empty());
        let theme = &self.theme.get();
        let latest = steps.last();
        let drops = steps.iter().filter(|step| step.reuse_drop.is_some()).count();
        // Keep the token label and counts plain to match the rendered spans.
        let mut spans = vec![
            Span::raw(if self.expanded.get() { "- " } else { "+ " }),
            Span::raw("Tokens"),
            Span::raw(format!(
                ": {} {} · latest: {} new · {} cached · {} total",
                steps.len(),
                if steps.len() == 1 { "step" } else { "steps" },
                locale(latest.map_or(0.0, |step| step.new_tokens)),
                locale(latest.map_or(0.0, |step| step.cached)),
                locale(latest.map_or(0.0, |step| step.total)),
            )),
        ];
        if drops > 0 {
            spans.push(Span::styled(
                format!(" · ! {drops} likely cache {}", if drops == 1 { "bust" } else { "busts" }),
                Style::new().fg(theme.text.feedback.warning.base),
            ));
        }
        self.summary.fg(self.summary_color(theme)).set_text(spans);

        self.table.clear();
        self.table.visible(self.expanded.get());
        if !self.expanded.get() {
            return;
        }
        let columns = usage_columns(&steps);
        let row = |app: &App| View::new(app).column().padding_edge(Edge::Left, 2);
        let header = usage_row("Step", ["New", "Cached", "Total"], columns);
        self.table.add(&row(&self.app).child(&Text::new(&self.app, header).fg(theme.text.muted).italic()));
        for step in steps.iter() {
            let line = row(&self.app);
            let fg = if self.verbose.get() && step.finish == "tool-call" { theme.text.base } else { theme.text.muted };
            let [mut new, mut cached, mut total] = [[0; TOKEN_NUMBER_BYTES]; 3];
            line.add(&Text::new(
                &self.app,
                Span::styled(
                    usage_row(
                        &step.finish,
                        [
                            locale_in(step.new_tokens, &mut new),
                            locale_in(step.cached, &mut cached),
                            locale_in(step.total, &mut total),
                        ],
                        columns,
                    ),
                    Style::new().fg(fg),
                ),
            ));
            if !step.tools.is_empty() {
                let name_width = step.tools.iter().map(|(name, _)| name.chars().count()).max().unwrap_or(0) + 2;
                let tools = View::new(&self.app).column().padding_edge(Edge::Left, 2);
                for (name, summary) in &step.tools {
                    tools.add(
                        &View::new(&self.app)
                            .row()
                            .child(
                                &Text::new(&self.app, name.as_str())
                                    .width(name_width as u16)
                                    .shrink(0.0)
                                    .fg(theme.text.muted)
                                    .bold(),
                            )
                            .child(
                                &Text::new(&self.app, summary.as_str())
                                    .fg(theme.text.muted)
                                    .dim()
                                    .wrap(WrapMode::Word)
                                    .grow(1.0)
                                    .basis(Length::Auto)
                                    .min_width(0),
                            ),
                    );
                }
                line.add(&tools);
            }
            if let Some(drop) = step.reuse_drop {
                line.add(
                    &Text::new(
                        &self.app,
                        format!("! Likely cache bust: {} fewer cached tokens than the previous step", locale(drop)),
                    )
                    .fg(theme.text.feedback.warning.base),
                );
            }
            self.table.add(&line);
        }
    }
}

pub fn total(message: &SessionMessageAssistant) -> f64 {
    message
        .tokens
        .as_ref()
        .map_or(0.0, |tokens| tokens.input + tokens.output + tokens.reasoning + tokens.cache.read + tokens.cache.write)
}

pub fn cache_reuse_drop(previous: Option<&CacheUsage>, current: &CacheUsage) -> Option<f64> {
    let previous = previous?;
    if previous.model != current.model {
        return None;
    }
    let drop = previous.read - current.read;
    // OpenAI cache reads can move between one and two 1,024-token buckets without a material loss.
    if current.model.provider_id.as_str() == "openai" && (1024.0..=2048.0).contains(&drop) {
        return None;
    }
    (drop > 0.0).then_some(drop)
}

// Reuse retained summaries on large verbose turns without changing what
// the table will display when opened later.
#[inline]
fn build_steps<'a, const REUSE: bool>(
    messages: impl Iterator<Item = &'a SessionMessageAssistant>,
    previous: Option<&CacheUsage>,
    verbose: bool,
    old: Vec<Step>,
) -> (Vec<Step>, bool) {
    let mut same = REUSE;
    let mut old = old.into_iter();
    let mut previous = previous.cloned();
    let steps = messages
        .filter_map(|message| {
            let tokens = message.tokens.as_ref()?;
            let total = total(message);
            if total == 0.0 {
                return None;
            }
            let current = CacheUsage::of(message);
            let reuse_drop = cache_reuse_drop(previous.as_ref(), &current);
            previous = Some(current);
            let finish = match &message.finish {
                Some(SessionMessageAssistantFinish::ToolCalls) => "tool-call".to_owned(),
                Some(finish) => finish.as_str().to_owned(),
                None => "unknown".to_owned(),
            };
            let prior = if REUSE { old.next() } else { None };
            if REUSE {
                same &= prior.as_ref().is_some_and(|step| {
                    step.finish == finish
                        && step.new_tokens == total - tokens.cache.read
                        && step.cached == tokens.cache.read
                        && step.total == total
                        && step.reuse_drop == reuse_drop
                });
            }
            let mut prior_tools = prior.map(|step| step.tools.into_iter());
            let tools = if verbose {
                message
                    .content
                    .iter()
                    .filter_map(|item| match item {
                        SessionMessageAssistantContentItem::Tool(tool) => {
                            if REUSE && let Some((name, summary)) = prior_tools.as_mut().and_then(Iterator::next) {
                                let name_same = name == tool.name;
                                let (summary, summary_same) = tool_summary::<true>(tool, Some(summary));
                                same &= name_same && summary_same;
                                Some((if name_same { name } else { tool.name.clone() }, summary))
                            } else {
                                same = false;
                                Some((tool.name.clone(), tool_summary::<false>(tool, None).0))
                            }
                        }
                        _ => None,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            if REUSE {
                same &= prior_tools.and_then(|mut tools| tools.next()).is_none();
            }
            Some(Step {
                finish,
                tools,
                new_tokens: total - tokens.cache.read,
                cached: tokens.cache.read,
                total,
                reuse_drop,
            })
        })
        .collect();
    if REUSE {
        same &= old.next().is_none();
    }
    (steps, same)
}

fn raw_summary<const REUSE: bool>(text: &str, previous: Option<String>) -> (String, bool) {
    if REUSE && let Some(previous) = previous {
        if previous == text {
            return (previous, true);
        }
    }
    (text.to_owned(), false)
}

fn tool_summary<const REUSE: bool>(
    tool: &opencode_api::generated::SessionMessageAssistantTool,
    previous: Option<String>,
) -> (String, bool) {
    use opencode_api::generated::SessionMessageAssistantToolState as State;
    let input = match &tool.state {
        State::Streaming(state) => return raw_summary::<REUSE>(&state.input, previous),
        State::Running(state) => &state.input,
        State::Completed(state) => &state.input,
        State::Error(state) => &state.input,
        State::Unknown(value) => match value.get("input") {
            Some(serde_json::Value::String(text)) => return raw_summary::<REUSE>(text, previous),
            Some(serde_json::Value::Object(map)) => {
                return summarize::<REUSE>(map.iter().map(|(k, v)| (k.as_str(), v)), |key| map.get(key), previous);
            }
            _ => return raw_summary::<REUSE>("", previous),
        },
    };
    summarize::<REUSE>(input.iter().map(|(k, v)| (k.as_str(), v)), |key| input.get(key), previous)
}

fn summarize<'a, const REUSE: bool>(
    input: impl Iterator<Item = (&'a str, &'a serde_json::Value)> + Clone,
    get: impl Fn(&str) -> Option<&'a serde_json::Value>,
    previous: Option<String>,
) -> (String, bool) {
    use serde_json::Value;
    use std::fmt::{self, Write};

    let primary = ["command", "id", "pattern", "url", "query", "path", "description", "code"]
        .into_iter()
        .find_map(|key| get(key).map(|value| (key, value)));
    let render = |out: &mut dyn Write| -> fmt::Result {
        let mut started = false;
        let parts = primary.into_iter().map(|(_, value)| (None, value)).chain(
            input
                .clone()
                .filter(|(name, _)| Some(*name) != primary.map(|(name, _)| name))
                .map(|(name, value)| (Some(name), value)),
        );
        for (name, value) in parts {
            if !matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
                || (name.is_none() && value.as_str() == Some(""))
            {
                continue;
            }
            if started {
                out.write_str("  ")?;
            }
            started = true;
            if let Some(name) = name {
                out.write_str(name)?;
                out.write_str(": ")?;
            }
            match value {
                Value::String(text) => out.write_str(text)?,
                Value::Number(number) => write!(out, "{number}")?,
                Value::Bool(value) => out.write_str(if *value { "true" } else { "false" })?,
                _ => unreachable!(),
            }
        }
        Ok(())
    };
    // Compare formatted bytes, not JSON equality: field order and formatted
    // numbers are part of the visible summary.
    struct Matches<'a>(&'a str);
    impl Write for Matches<'_> {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0 = self.0.strip_prefix(text).ok_or(fmt::Error)?;
            Ok(())
        }
    }
    if REUSE && let Some(previous) = previous {
        let mut out = Matches(&previous);
        if render(&mut out).is_ok() && out.0.is_empty() {
            return (previous, true);
        }
    }
    // Preallocate the visible text exactly so one long argument followed by
    // a short one does not double the capacity of a retained summary.
    struct Length(usize);
    impl Write for Length {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0 = self.0.saturating_add(text.len());
            Ok(())
        }
    }

    let mut length = Length(0);
    render(&mut length).expect("string lengths are countable");
    let mut out = String::with_capacity(length.0);
    render(&mut out).expect("write to string");
    (out, false)
}

/// The footer's duration and fallback throughput use the same prompt.
struct TurnMetrics<'a> {
    messages: &'a [SessionMessageInfo],
    index: Option<usize>,
    legacy: bool,
    input: std::cell::OnceCell<Option<usize>>,
}

impl TurnMetrics<'_> {
    fn input(&self) -> Option<usize> {
        *self.input.get_or_init(|| input_index(self.messages, self.index.unwrap_or(self.messages.len()), self.legacy))
    }

    fn duration(&self, message: &SessionMessageAssistant) -> f64 {
        let Some(completed) = message.time.completed else { return 0.0 };
        let start = self.input().and_then(|i| self.messages.get(i)).map_or(message.time.created, created);
        (completed - start).max(0.0)
    }

    fn tokens_per_second(&self) -> Option<f64> {
        let messages = self.messages;
        let index = self.index;
        // Core closes a response block at steering or settlement, sometimes on a tool.
        // A measured zero is valid. Never substitute fragment timings for an incomplete aggregate.
        if let Some(SessionMessageInfo::Assistant(step)) =
            index.and_then(|at| messages.get(at)).or_else(|| messages.last())
            && let Some(metadata) = &step.metadata
            && let Some(ms) = metadata.get("proteus").and_then(|data| data.get("modelElapsedMs"))
        {
            let elapsed = ms.as_f64().filter(|ms| *ms > 0.0)?;
            let output = step.tokens.as_ref()?.output;
            return (output >= 0.0).then(|| output * 1000.0 / elapsed);
        }
        let end = index.map_or(messages.len(), |index| index + 1);
        // Including the current assistant cannot change the search: a settled
        // assistant only stops it after a prompt has already been encountered.
        let input = if index.is_none()
            || matches!(index.and_then(|i| messages.get(i)), Some(SessionMessageInfo::Assistant(_)))
        {
            self.input()
        } else {
            input_index(messages, end, self.legacy)
        };
        let start = input.map_or(0, |i| i + 1);
        // Match f64::sum's initial value and the journal order for each sum.
        let zero = std::iter::empty::<f64>().sum::<f64>();
        let (output, total) = messages[start.min(end)..end]
            .iter()
            .filter_map(|item| match item {
                SessionMessageInfo::Assistant(step) => Some(step),
                _ => None,
            })
            .try_fold((zero, zero), |(output, total), step| {
                let start = step.time.first_token.unwrap_or(step.time.created);
                // An unfinished step invalidates throughput for the whole turn.
                let duration = (step.time.streamed? - start).max(0.0);
                let tokens = step.tokens.as_ref().map_or(0.0, |tokens| tokens.output + tokens.reasoning);
                Some((output + tokens, total + duration))
            })?;
        if output <= 0.0 || total <= 0.0 {
            return None;
        }
        Some(output / (total / 1000.0))
    }
}

/// The turn's prompt before `end`: the nearest input in legacy sessions, else the first input
/// after the previous idle marker. A page can contain older turns without markers, too.
fn input_index(messages: &[SessionMessageInfo], end: usize, legacy: bool) -> Option<usize> {
    let mut input = None;
    for index in (0..end.min(messages.len())).rev() {
        match &messages[index] {
            SessionMessageInfo::Idle(_) => return input,
            SessionMessageInfo::Assistant(step) if input.is_some() && settled(step) => return input,
            SessionMessageInfo::User(_) | SessionMessageInfo::Synthetic(_) => {
                if legacy {
                    return Some(index);
                }
                input = Some(index);
            }
            _ => {}
        }
    }
    input
}

fn created(message: &SessionMessageInfo) -> f64 {
    opencode_store::MessageExt::created(message)
}

fn usage_columns(steps: &[Step]) -> (usize, usize, usize, usize) {
    let headers = ("Step".len(), "New".len(), "Cached".len(), "Total".len());
    if steps.is_empty() {
        return headers;
    }

    let mut step = headers.0;
    // Only the most negative and most positive value can set a column width.
    // Starting at zero also handles NaN (formatted as zero) without a special case.
    let mut limits = [(0.0f64, 0.0f64); 3];
    for entry in steps {
        step = step.max(entry.finish.chars().count());
        for ((low, high), value) in limits.iter_mut().zip([entry.new_tokens, entry.cached, entry.total]) {
            *low = low.min(value);
            *high = high.max(value);
        }
    }
    let [new, cached, total] = limits.map(|(low, high)| {
        let positive = number_width(high);
        if low == 0.0 { positive } else { positive.max(number_width(low)) }
    });
    (step, new.max(headers.1), cached.max(headers.2), total.max(headers.3))
}

/// Finish labels use scalar widths like str's formatter; all numeric fields and
/// headings are ASCII. Reserve the exact output before adding any padding.
fn usage_row(label: &str, values: [&str; 3], columns: (usize, usize, usize, usize)) -> String {
    let label_pad = (columns.0 + 2).saturating_sub(label.chars().count());
    let widths = [columns.1, columns.2, columns.3];
    let pads: [usize; 3] = std::array::from_fn(|index| widths[index].saturating_sub(values[index].len()));
    let bytes = label.len()
        + label_pad
        + 4
        + values.iter().map(|value| value.len()).sum::<usize>()
        + pads.iter().sum::<usize>();
    let mut row = String::with_capacity(bytes);
    row.push_str(label);
    push_usage_padding(&mut row, label_pad);
    for (index, (value, pad)) in values.into_iter().zip(pads).enumerate() {
        if index != 0 {
            row.push_str("  ");
        }
        push_usage_padding(&mut row, pad);
        row.push_str(value);
    }
    row
}

fn push_usage_padding(row: &mut String, mut width: usize) {
    const SPACES: &str = "                                ";
    while width >= SPACES.len() {
        row.push_str(SPACES);
        width -= SPACES.len();
    }
    row.push_str(&SPACES[..width]);
}

fn number_width(value: f64) -> usize {
    let rounded = value.round() as i64;
    let digits = 1 + rounded.unsigned_abs().checked_ilog10().unwrap_or(0) as usize;
    digits + (digits - 1) / 3 + usize::from(rounded < 0)
}

// Nineteen decimal digits, six separators and the sign of i64::MIN.
const TOKEN_NUMBER_BYTES: usize = 26;

fn locale_in(value: f64, buf: &mut [u8; TOKEN_NUMBER_BYTES]) -> &str {
    let rounded = value.round() as i64;
    let mut remaining = rounded.unsigned_abs();
    let mut start = buf.len();
    let mut group = 0;
    loop {
        start -= 1;
        buf[start] = b'0' + (remaining % 10) as u8;
        remaining /= 10;
        if remaining == 0 {
            break;
        }
        group += 1;
        if group == 3 {
            start -= 1;
            buf[start] = b',';
            group = 0;
        }
    }
    if rounded < 0 {
        start -= 1;
        buf[start] = b'-';
    }
    std::str::from_utf8(&buf[start..]).expect("token numbers are ASCII")
}

pub fn locale(value: f64) -> String {
    locale_in(value, &mut [0; TOKEN_NUMBER_BYTES]).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_verbose_usage_reuses_exact_tool_summaries() {
        use serde_json::json;
        let argument = "aé中".repeat(20_000);
        let message = |input: serde_json::Value, output: u64| {
            serde_json::from_value::<SessionMessageAssistant>(json!({
                "id":"msg_test", "type":"assistant", "agent":"build",
                "model":{"providerID":"provider","id":"model"}, "time":{"created":1000},
                "finish":"tool-calls",
                "tokens":{"input":100,"output":output,"reasoning":0,"cache":{"read":0,"write":0}},
                "content":[
                    {"type":"tool","name":"read","id":"call_1","time":{"created":1000},
                     "state":{"status":"completed","input":input,"content":[]}},
                    {"type":"tool","name":"patch","id":"call_2","time":{"created":1000},
                     "state":{"status":"streaming","input":argument}},
                    {"type":"tool","name":"future","id":"call_3","time":{"created":1000},
                     "state":{"status":"future","input":{"command":"other","flag":true,"ignored":{"x":1}}}}
                ]
            })).unwrap()
        };
        let input = json!({"zeta":"tail","command":argument,"id":"target","ignored":{"secret":true}});
        let m = message(input.clone(), 5);
        let (old, _) = build_steps::<false>(std::iter::once(&m), None, true, Vec::new());
        let ptr = old[0].tools[0].1.as_ptr();
        let (same_rows, same) = build_steps::<true>(std::iter::once(&m), None, true, old);
        assert!(same);
        assert_eq!(same_rows[0].tools[0].1.as_ptr(), ptr);
        assert!(same_rows[0].tools[0].1.ends_with("  zeta: tail  id: target"));
        assert_eq!(same_rows[0].tools[2].1, "other  flag: true");

        // Token changes must refresh the row while preserving unchanged text.
        let m = message(input, 6);
        let (updated, same) = build_steps::<true>(std::iter::once(&m), None, true, same_rows);
        assert!(!same);
        assert_eq!(updated[0].tools[0].1.as_ptr(), ptr);
        let (expected, _) = build_steps::<false>(std::iter::once(&m), None, true, Vec::new());
        assert_eq!(updated, expected);

        // Map equality alone is not enough: output order is observable.
        let reordered = message(json!({"id":"target","command":argument,"zeta":"tail"}), 6);
        let (changed, same) = build_steps::<true>(std::iter::once(&reordered), None, true, updated);
        assert!(!same);
        assert!(changed[0].tools[0].1.ends_with("  id: target  zeta: tail"));
        let (expected, _) = build_steps::<false>(std::iter::once(&reordered), None, true, Vec::new());
        assert_eq!(changed, expected);
        let (empty, same) = build_steps::<true>(std::iter::empty(), None, true, changed);
        assert!(empty.is_empty());
        assert!(!same);
    }

    #[test]
    fn usage_rows_preserve_scalar_alignment_and_spacing() {
        for label in ["", "tool-call", "生成完了", "e\u{301}", "🧭!"] {
            for (step, new, cached, total) in [(3, 4, 5, 6), (15, 17, 20, 27), (100, 64, 75, 41)] {
                let values = ["-3,200", "2", "1,024"];
                assert_eq!(
                    usage_row(label, values, (step, new, cached, total)),
                    format!(
                        "{:<step$}{:>new$}  {:>cached$}  {:>total$}",
                        label,
                        values[0],
                        values[1],
                        values[2],
                        step = step + 2,
                    ),
                );
            }
        }
    }

    #[test]
    fn token_column_widths_include_rounding_grouping_and_signs() {
        let row = |new_tokens, cached, total| Step {
            finish: "tool-call".into(),
            tools: Vec::new(),
            new_tokens,
            cached,
            total,
            reuse_drop: None,
        };
        assert_eq!(usage_columns(&[row(-9_999.5, f64::NAN, f64::NEG_INFINITY)]), (9, 7, 6, 26));
        assert_eq!(
            usage_columns(&[row(99_999.0, 999_999.0, f64::INFINITY), row(-9_999.5, -999_999.5, 0.0)]),
            (9, 7, 10, 25)
        );
    }
}
