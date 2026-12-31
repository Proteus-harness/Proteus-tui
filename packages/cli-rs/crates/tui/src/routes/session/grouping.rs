//! Fold transcript entries into expandable exploration, reasoning, instruction, and activity groups.

mod branches;
pub(crate) use branches::parent;

use std::collections::{HashMap, HashSet};

use opencode_api::generated::{
    SessionMessageAssistant, SessionMessageAssistantContentItem, SessionMessageAssistantReasoning,
    SessionMessageAssistantTool, SessionMessageAssistantToolState, SessionMessageCompaction,
};
use opencode_local::cli_config::{Grouping, Info, Verbosity};
use opencode_ui::motion::Spinner;
use opencode_ui::tool_info::{ExecuteStatus, ToolKind, canonical_tool_name, execute_call_refs, tool_metadata};
use opentui::widget::Markdown;

use opencode_store::MessageKey;

use super::messages::list::{Context, Events, Messages, NO_MESSAGE, Part, Row, RowEvent, Spec};
use super::messages::reasoning;
use opencode_ui::locale::duration;

use crate::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Activity,
    Reasoning,
    Exploration,
    Instructions,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Activity => "activity",
            Self::Reasoning => "reasoning",
            Self::Exploration => "exploration",
            Self::Instructions => "instructions",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Entry(Spec),
    Group(Group),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub kind: Kind,
    pub children: Vec<Node>,
    pub size: usize,
    pub completed: bool,
    /// The tool rows below that wait on a permission request, which show outside the group ([`partition_pending`]).
    pub pending: Vec<Spec>,
}

impl Group {
    fn new(kind: Kind) -> Self {
        Self { kind, children: Vec::new(), size: 0, completed: false, pending: Vec::new() }
    }

    fn push(&mut self, spec: Spec, path: &[Kind]) {
        self.size += 1;
        let Some((&kind, rest)) = path.split_first() else {
            self.children.push(Node::Entry(spec));
            return;
        };
        if let Some(Node::Group(previous)) = self.children.last_mut()
            && previous.kind == kind
        {
            previous.push(spec, rest);
        } else {
            let mut child = Self::new(kind);
            child.push(spec, rest);
            self.children.push(Node::Group(child));
        }
    }

    fn finish(mut self, closed: bool, index: Messages<'_>) -> Spec {
        self.completed = closed
            || (self.kind == Kind::Reasoning
                && consecutive_thoughts_done(&self.children, index).unwrap_or_else(|| {
                    self.children.iter().all(|child| matches!(child, Node::Entry(spec) if reasoning_done(spec, index)))
                }));
        Spec::Group(self)
    }

    /// `groupID`: the first leaf's message and part, the kind, and the nesting level.
    pub fn id(&self, level: usize) -> Option<GroupId> {
        let (message, part) = first_ref(&self.children)?;
        Some(GroupId { message, part, kind: self.kind, level })
    }

    /// The rows below, depth first (`descendants`).
    pub fn entries(&self) -> Vec<&Spec> {
        self.select_entries(Some)
    }

    fn select_entries<'a, T>(&'a self, mut select: impl FnMut(&'a Spec) -> Option<T>) -> Vec<T> {
        let mut entries = Vec::new();
        self.each_entry(&mut |spec| entries.extend(select(spec)));
        entries
    }

    fn thoughts_done(&self, index: Messages<'_>) -> bool {
        consecutive_thoughts_done(&self.children, index).unwrap_or_else(|| {
            self.children.iter().all(|node| match node {
                Node::Entry(spec) => reasoning_done(spec, index),
                Node::Group(group) => group.thoughts_done(index),
            })
        })
    }

    /// Header projection visits an ordered, wide same-message group without
    /// restarting the content walk for each reasoning ordinal. Prove the
    /// complete shape before calling the visitor; unusual trees use the old path.
    fn each_thought<'a>(
        &self,
        index: Messages<'a>,
        each: &mut impl FnMut(&'a SessionMessageAssistant, &'a SessionMessageAssistantReasoning),
    ) {
        if self.children.len() >= 128
            && let Some(Node::Entry(Spec::Part { message, part: Part::Reasoning(_) })) = self.children.first()
            && let Some(assistant) = index.assistant(*message)
            && self.children.iter().try_fold(None, |prior, node| match node {
                Node::Entry(Spec::Part { message: key, part: Part::Reasoning(ordinal) })
                    if key == message && prior.is_none_or(|p| p < *ordinal) =>
                {
                    Some(Some(*ordinal))
                }
                _ => None,
            }).is_some()
        {
            let mut parts = assistant.content.iter().filter_map(|item| match item {
                SessionMessageAssistantContentItem::Reasoning(part) => Some(part),
                _ => None,
            });
            let mut next = 0;
            for node in &self.children {
                let Node::Entry(Spec::Part { part: Part::Reasoning(ordinal), .. }) = node else { unreachable!() };
                let Some(part) = parts.nth(*ordinal - next) else { break };
                each(assistant, part);
                next = *ordinal + 1;
            }
            return;
        }
        self.each_entry(&mut |spec| {
            if let Some((message, part)) = thought(index, spec) {
                each(message, part);
            }
        });
    }

    /// [`Self::entries`] one at a time.
    pub fn each_entry<'a>(&'a self, each: &mut dyn FnMut(&'a Spec)) {
        for node in &self.children {
            match node {
                Node::Entry(spec) => each(spec),
                Node::Group(group) => group.each_entry(each),
            }
        }
    }
}

/// A group's identity: its first leaf, its kind and its nesting level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GroupId {
    pub message: MessageKey,
    pub part: Option<Part>,
    pub kind: Kind,
    pub level: usize,
}

impl GroupId {
    /// The ID the expanded groups are kept under: `<message>␟<part>␟<kind>␟<level>`.
    pub fn name(self, messages: &Messages<'_>) -> String {
        let mut name = String::new();
        self.write_name(messages, &mut name);
        name
    }

    fn write_name(self, messages: &Messages<'_>, name: &mut String) {
        use std::fmt::Write;

        let message = messages.get(self.message);
        name.clear();
        name.push_str(message.map_or("", SessionMessageInfo::id));
        name.push('\u{1f}');
        match self.part {
            Some(Part::Text(ordinal)) => write!(name, "text:{ordinal}").expect("write to String"),
            Some(Part::Reasoning(ordinal)) => write!(name, "reasoning:{ordinal}").expect("write to String"),
            Some(part @ Part::Tool(_)) => {
                if let Some(SessionMessageInfo::Assistant(assistant)) = message
                    && let Some(SessionMessageAssistantContentItem::Tool(tool)) = part.resolve(assistant)
                {
                    name.push_str(&tool.id);
                }
            }
            None => name.push_str("message"),
        }
        name.push('\u{1f}');
        name.push_str(self.kind.name());
        write!(name, "\u{1f}{}", self.level).expect("write to String");
    }
}

fn entry_ref(spec: &Spec) -> Option<(MessageKey, Option<Part>)> {
    match spec {
        Spec::Part { message, part } => Some((*message, Some(*part))),
        Spec::Message(key) => Some((*key, None)),
        _ => None,
    }
}

fn first_ref(nodes: &[Node]) -> Option<(MessageKey, Option<Part>)> {
    nodes.iter().find_map(|node| match node {
        Node::Entry(spec) => entry_ref(spec),
        Node::Group(group) => first_ref(&group.children),
    })
}

pub const DEFAULT_VERBOSITY: Verbosity = Verbosity::Low;

pub struct Settings {
    pub grouping: Cell<bool>,
    pub verbosity: Cell<Verbosity>,
    pub expanded: RefCell<HashMap<String, bool>>,
    depths: RefCell<HashMap<(MessageKey, Part), u16>>,
}

impl Settings {
    pub fn new(info: &Info) -> Rc<Self> {
        let settings = Rc::new(Self {
            grouping: Cell::new(true),
            verbosity: Cell::new(DEFAULT_VERBOSITY),
            expanded: RefCell::default(),
            depths: RefCell::default(),
        });
        settings.read(info);
        settings
    }

    pub fn read(&self, info: &Info) -> bool {
        let session = info.session.as_ref();
        let grouping = session.and_then(|session| session.grouping) != Some(Grouping::None);
        let verbosity = session.and_then(|session| session.verbosity).unwrap_or(DEFAULT_VERBOSITY);
        let grouping = self.grouping.replace(grouping) != grouping;
        let verbosity = self.verbosity.replace(verbosity) != verbosity;
        grouping || verbosity
    }

    fn open_by_default(&self, kind: Kind) -> bool {
        self.verbosity.get() == Verbosity::High && matches!(kind, Kind::Exploration | Kind::Instructions)
    }

    pub fn expanded(&self, id: &str, kind: Kind) -> bool {
        self.expanded.borrow().get(id).copied().unwrap_or_else(|| self.open_by_default(kind))
    }

    /// Return the disclosure preference, naming a group only if an override exists.
    pub fn group_expanded(&self, id: GroupId, messages: &Messages<'_>) -> bool {
        self.group_expanded_into(id, messages, &mut String::new())
    }

    fn group_expanded_into(&self, id: GroupId, messages: &Messages<'_>, name: &mut String) -> bool {
        let expanded = self.expanded.borrow();
        if expanded.is_empty() {
            return self.open_by_default(id.kind);
        }
        id.write_name(messages, name);
        expanded.get(name.as_str()).copied().unwrap_or_else(|| self.open_by_default(id.kind))
    }

    /// `groupedKind`: reasoning groups while thinking is hidden, exploration unless grouping is off.
    pub fn grouped(&self, kind: Kind, hide_thinking: bool) -> bool {
        match kind {
            Kind::Reasoning => hide_thinking,
            Kind::Exploration => self.grouping.get(),
            _ => true,
        }
    }

    /// `rowWeight`: the entries a row renders. Closed groups render their header only.
    pub(super) fn weights(&self, specs: &[Spec], hide_thinking: bool, messages: &Messages<'_>) -> Vec<usize> {
        // After a reader changes a disclosure, every group looks up its name.
        // Reuse one temporary name for the whole projection, including nested groups.
        let mut name = String::new();
        specs
            .iter()
            .map(|spec| match spec {
                Spec::Group(group) => self.group_weight(group, 0, hide_thinking, messages, &mut name),
                _ => 1,
            })
            .collect()
    }

    fn group_weight(
        &self,
        group: &Group,
        level: usize,
        hide_thinking: bool,
        messages: &Messages<'_>,
        name: &mut String,
    ) -> usize {
        if !self.grouped(group.kind, hide_thinking) {
            return group.size;
        }
        let Some(id) = group.id(level) else { return 1 };
        if !self.group_expanded_into(id, messages, name) {
            return 1;
        }
        1 + group
            .children
            .iter()
            .map(|child| match child {
                Node::Group(child) => self.group_weight(child, level + 1, hide_thinking, messages, name),
                Node::Entry(_) => 1,
            })
            .sum::<usize>()
    }
}

/// `rowsBefore`: the first row such that the rows from it to `end` weigh at least `budget`.
pub fn rows_before(weights: &[usize], end: usize, budget: usize) -> usize {
    let (mut index, mut spent) = (end, 0);
    while index > 0 && spent < budget {
        index -= 1;
        spent += weights[index];
    }
    index
}

/// `rowsAfter`: the row after the last one such that the rows from `start` weigh at least `budget`.
pub fn rows_after(weights: &[usize], start: usize, budget: usize) -> usize {
    let (mut index, mut spent) = (start, 0);
    while index < weights.len() && spent < budget {
        spent += weights[index];
        index += 1;
    }
    index
}

pub fn project(mut rows: Vec<Spec>, index: Messages<'_>, verbosity: Verbosity) -> Vec<Spec> {
    let mut written = 0;
    let mut open: Option<Group> = None;
    for read in 0..rows.len() {
        let (path, closes) = path(&rows[read], index, verbosity);
        if let Some(group) = open.take_if(|group| path.first() != Some(&group.kind)) {
            // This group consumed at least one earlier row, so its output slot precedes the unread row.
            rows[written] = group.finish(closes || !path.is_empty(), index);
            written += 1;
        }
        match path.split_first() {
            Some((&kind, rest)) => {
                let spec = std::mem::replace(&mut rows[read], Spec::Message(NO_MESSAGE));
                open.get_or_insert_with(|| Group::new(kind)).push(spec, rest);
            }
            None => {
                if written != read {
                    rows[written] = std::mem::replace(&mut rows[read], Spec::Message(NO_MESSAGE));
                }
                written += 1;
            }
        }
    }
    if let Some(group) = open {
        rows[written] = group.finish(false, index);
        written += 1;
    }
    rows.truncate(written);
    // A dense group can collapse hundreds of input slots to one. Keep at most the
    // input-independent capacity of a geometrically grown output of this size.
    let capacity = if written == 0 { 0 } else { written.max(4).next_power_of_two() };
    if rows.capacity() > capacity {
        rows.shrink_to(capacity);
    }
    rows
}

/// `partitionPending`: moves the exploration tools waiting on a permission request (by tool call ID) to the end
/// of their group, keeping the order otherwise, and records the waiting rows of exploration and activity groups.
pub fn partition_pending(specs: &mut [Spec], pending: &HashSet<&str>, index: Messages<'_>) {
    let blocked = |spec: &Spec| {
        matches!(spec, Spec::Part { message, part: part @ Part::Tool(_) }
            if tool(index, *message, part).is_some_and(|tool| pending.contains(tool.id.as_str())))
    };
    for spec in specs {
        let Spec::Group(group) = spec else { continue };
        if !matches!(group.kind, Kind::Exploration | Kind::Activity) {
            continue;
        }
        if pending.is_empty() {
            group.pending = Vec::new();
            continue;
        }
        if group.kind == Kind::Exploration {
            let waiting: Vec<_> =
                group.children.extract_if(.., |node| matches!(node, Node::Entry(spec) if blocked(spec))).collect();
            group.children.extend(waiting);
        }
        group.pending = group.select_entries(|spec| blocked(spec).then(|| spec.clone()));
    }
}

/// A row's grouping path (`partPath`, `messagePath`) and whether it closes the group before it.
fn path(spec: &Spec, index: Messages<'_>, verbosity: Verbosity) -> (&'static [Kind], bool) {
    let low = verbosity == Verbosity::Low;
    match spec {
        Spec::Message(key) => {
            let message = index.get(*key);
            // A running compaction is pending and leaves the group before it open.
            let running = matches!(message, Some(SessionMessageInfo::Compaction(SessionMessageCompaction::Running(_))));
            let path: &[Kind] = if instruction_path_refs(message).next().is_none() {
                &[]
            } else if low {
                &[Kind::Activity, Kind::Instructions]
            } else {
                &[Kind::Instructions]
            };
            (path, !running)
        }
        Spec::Part { message, part } => {
            let kind = match part {
                Part::Tool(_) => tool(index, *message, part).map(|tool| ToolKind::of_ignore_ascii_case(&tool.name)),
                _ => None,
            };
            let exploration = matches!(
                kind,
                Some(ToolKind::Read | ToolKind::Glob | ToolKind::Grep | ToolKind::WebFetch | ToolKind::WebSearch)
            );
            let path: &[Kind] = match part {
                Part::Text(_) => &[],
                Part::Tool(_) if matches!(kind, Some(ToolKind::Question | ToolKind::Subagent)) => &[],
                Part::Reasoning(_) if low => &[Kind::Activity, Kind::Reasoning],
                Part::Reasoning(_) => &[Kind::Reasoning],
                Part::Tool(_) if exploration && low => &[Kind::Activity, Kind::Exploration],
                Part::Tool(_) if exploration => &[Kind::Exploration],
                Part::Tool(_) if low => &[Kind::Activity],
                Part::Tool(_) => &[],
            };
            (path, true)
        }
        _ => (&[], true),
    }
}

fn tool<'a>(index: Messages<'a>, message: MessageKey, part: &Part) -> Option<&'a SessionMessageAssistantTool> {
    match part.resolve(index.assistant(message)?)? {
        SessionMessageAssistantContentItem::Tool(tool) => Some(tool),
        _ => None,
    }
}

/// One assistant can contain many separate reasoning parts. Their row keys
/// are ordinals (including blank parts); walk the content once for an ordered
/// direct group instead of resolving every ordinal from its start.
fn consecutive_thoughts_done(children: &[Node], index: Messages<'_>) -> Option<bool> {
    if children.len() < 128 {
        return None;
    }
    let (
        Some(Node::Entry(Spec::Part { message: first, part: Part::Reasoning(_) })),
        Some(Node::Entry(Spec::Part { message: last, part: Part::Reasoning(_) })),
    ) = (children.first(), children.last()) else {
        return None;
    };
    if first != last {
        return None;
    }
    let mut thoughts = index.assistant(*first)?.content.iter().filter_map(|item| match item {
        SessionMessageAssistantContentItem::Reasoning(part) => Some(part),
        _ => None,
    });
    let mut next = 0;
    for child in children {
        let Node::Entry(Spec::Part { message, part: Part::Reasoning(ordinal) }) = child else {
            return None;
        };
        if message != first || *ordinal < next {
            return None;
        }
        let Some(thought) = thoughts.nth(*ordinal - next) else { return Some(false) };
        if !thought.time.as_ref().is_some_and(|time| time.completed.is_some()) {
            return Some(false);
        }
        next = *ordinal + 1;
    }
    Some(true)
}

fn reasoning_done(spec: &Spec, index: Messages<'_>) -> bool {
    thought(index, spec).is_some_and(|(_, part)| part.time.as_ref().is_some_and(|time| time.completed.is_some()))
}

pub fn instruction_paths(message: Option<&SessionMessageInfo>) -> Vec<String> {
    instruction_path_refs(message).map(str::to_owned).collect()
}

pub(super) fn instruction_path_refs(message: Option<&SessionMessageInfo>) -> impl Iterator<Item = &str> + Clone {
    let metadata = match message {
        Some(SessionMessageInfo::Synthetic(message)) => message.metadata.as_ref(),
        _ => None,
    };
    metadata
        .and_then(|metadata| metadata.get("instruction"))
        .and_then(|instruction| instruction.as_object())
        .and_then(|instruction| instruction.get("paths"))
        .and_then(|paths| paths.as_array())
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
}

#[derive(Default)]
struct Exploration {
    // At most the five distinct tool categories below, in order of first appearance.
    counts: [(&'static str, usize); 5],
    used: usize,
    running: bool,
}

impl Exploration {
    fn push(&mut self, tool: &SessionMessageAssistantTool) {
        self.running |= tool.time.completed.is_none();
        let name = match ToolKind::of(&tool.name) {
            ToolKind::Grep | ToolKind::Glob | ToolKind::WebSearch => "search",
            ToolKind::WebFetch => "fetch",
            ToolKind::Shell => "shell",
            ToolKind::Read => "read",
            _ => "generic",
        };
        match self.counts[..self.used].iter_mut().find(|(other, _)| *other == name) {
            Some((_, count)) => *count += 1,
            None => {
                self.counts[self.used] = (name, 1);
                self.used += 1;
            }
        }
    }

    fn label(&self, completed: bool) -> String {
        use std::fmt::Write as _;

        let mut label = String::from(if completed { "Explored: " } else { "Exploring: " });
        for (index, &(name, count)) in self.counts[..self.used].iter().enumerate() {
            if index > 0 {
                label.push_str(", ");
            }
            let suffix = match (count, name) {
                (1, _) => "",
                (_, "search" | "fetch") => "es",
                _ => "s",
            };
            let _ = write!(label, "{count} {name}{suffix}");
        }
        label
    }
}

pub fn exploration_label(tools: &[&SessionMessageAssistantTool], completed: bool) -> String {
    let mut summary = Exploration::default();
    for tool in tools {
        summary.push(tool);
    }
    summary.label(completed)
}

pub enum Activity<'a> {
    Thought(&'a SessionMessageAssistant, &'a SessionMessageAssistantReasoning),
    Tool(&'a SessionMessageAssistantTool),
}

impl Activity<'_> {
    fn active(&self, closed: bool) -> bool {
        match self {
            Self::Thought(message, part) => {
                !closed
                    && part.time.as_ref().and_then(|time| time.completed).is_none()
                    && message.time.completed.is_none()
            }
            Self::Tool(tool) => matches!(
                tool.state,
                SessionMessageAssistantToolState::Streaming(_) | SessionMessageAssistantToolState::Running(_)
            ),
        }
    }
}

/// A single borrowed reasoning walk for a wide activity group. The
/// ordinal includes hidden/blank parts. A reordered or repeated ordinal,
/// another assistant, or an exhausted run starts an exact new walk.
#[derive(Default)]
struct ActivityReasoning<'a> {
    run: Option<ReasoningRun<'a>>,
}

struct ReasoningRun<'a> {
    assistant: &'a SessionMessageAssistant,
    next: usize,
    parts: std::slice::Iter<'a, SessionMessageAssistantContentItem>,
}

impl<'a> ActivityReasoning<'a> {
    fn resolve(
        &mut self,
        assistant: &'a SessionMessageAssistant,
        ordinal: usize,
    ) -> Option<&'a SessionMessageAssistantReasoning> {
        if self.run.as_ref().is_none_or(|run| !std::ptr::eq(run.assistant, assistant) || ordinal < run.next) {
            self.run = Some(ReasoningRun { assistant, next: 0, parts: assistant.content.iter() });
        }
        let run = self.run.as_mut()?;
        let part = run.parts.by_ref().filter_map(|item| match item {
            SessionMessageAssistantContentItem::Reasoning(part) => Some(part),
            _ => None,
        }).nth(ordinal - run.next);
        match part {
            Some(part) => {
                run.next = ordinal + 1;
                Some(part)
            }
            None => {
                // An invalid ordinal must not hide a later valid one.
                self.run = None;
                None
            }
        }
    }
}

fn activity_items<'a, const WIDE: bool>(
    group: &Group,
    index: Messages<'a>,
    pending: &[Spec],
) -> (Vec<Activity<'a>>, usize) {
    let mut files = HashSet::new();
    let mut thoughts = ActivityReasoning::default();
    let items = group.select_entries(|spec| {
        if let Spec::Message(key) = spec {
            files.extend(instruction_path_refs(index.get(*key)));
        }
        if pending.contains(spec) {
            return None;
        }
        let Spec::Part { message, part } = spec else { return None };
        let assistant = index.assistant(*message)?;
        if WIDE && let Part::Reasoning(ordinal) = part && assistant.content.len() >= 128 {
            return thoughts.resolve(assistant, *ordinal).map(|part| Activity::Thought(assistant, part));
        }
        match part.resolve(assistant)? {
            SessionMessageAssistantContentItem::Reasoning(part) => Some(Activity::Thought(assistant, part)),
            SessionMessageAssistantContentItem::Tool(tool) => Some(Activity::Tool(tool)),
            _ => None,
        }
    });
    (items, files.len())
}

/// Show a single result for a completed block of tools. Mixed groups and
/// running calls keep their own summary, including any text about pending work.
fn finished_tools(items: &[Activity<'_>]) -> Option<bool> {
    let mut failed = false;
    for item in items {
        let Activity::Tool(tool) = item else { return None };
        match &tool.state {
            SessionMessageAssistantToolState::Completed(result) => {
                failed |= result.metadata.as_ref().and_then(|m| m.get("error")).and_then(|v| v.as_bool()) == Some(true);
            }
            SessionMessageAssistantToolState::Error(_) => failed = true,
            _ => return None,
        }
    }
    (!items.is_empty()).then_some(failed)
}

/// `summarizeActivity`: Low's summary, e.g. `3 commands, 1 edit, 2 thoughts, 4 reads`. Until something
/// finishes, the label is the first running item's status. Returns the label and whether any item runs.
pub fn activity_summary(items: &[Activity<'_>], instructions: usize, closed: bool) -> (String, bool) {
    let mut counts =
        [("command", 0), ("edit", 0), ("thought", 0), ("read", 0), ("tool", 0), ("instruction", instructions)];
    let mut add = |name: &str| {
        if let Some((_, count)) = counts.iter_mut().find(|(other, _)| *other == name) {
            *count += 1;
        }
    };
    let mut first_active = None;
    for item in items {
        let active = item.active(closed);
        if active && first_active.is_none() {
            first_active = Some(item);
        }
        match item {
            Activity::Thought(_, part) => {
                if !active && reasoning::visible(&part.text) {
                    add("thought");
                }
            }
            Activity::Tool(tool) => {
                let kind = ToolKind::of(&tool.name);
                if kind == ToolKind::Execute {
                    let metadata = tool_metadata(&tool.state);
                    let mut finished = false;
                    for call in execute_call_refs(metadata.get("toolCalls")) {
                        if call.status != ExecuteStatus::Running {
                            finished = true;
                            add(if ToolKind::of(call.tool) == ToolKind::Read { "read" } else { "tool" });
                        }
                    }
                    if !finished && !active {
                        add("tool");
                    }
                    continue;
                }
                if active {
                    continue;
                }
                add(match kind {
                    ToolKind::Shell => "command",
                    ToolKind::Read => "read",
                    ToolKind::Edit | ToolKind::Write | ToolKind::Patch => "edit",
                    _ => "tool",
                });
            }
        }
    }
    use std::fmt::Write as _;

    let mut label = String::new();
    for (name, count) in counts.into_iter().filter(|(_, count)| *count > 0) {
        if !label.is_empty() {
            label.push_str(", ");
        }
        let _ = write!(label, "{count} {name}{}", if count == 1 { "" } else { "s" });
    }
    if label.is_empty()
        && let Some(item) = first_active
    {
        label = busy_label(item);
    }
    (label, first_active.is_some())
}

fn busy_label(item: &Activity<'_>) -> String {
    let Activity::Tool(tool) = item else { return "Thinking…".to_owned() };
    let noun = match ToolKind::of(&tool.name) {
        ToolKind::Shell => "command",
        ToolKind::Execute => "code",
        _ => canonical_tool_name(&tool.name),
    };
    let verb = match tool.state {
        SessionMessageAssistantToolState::Streaming(_) => "Preparing",
        _ => "Running",
    };
    format!("{verb} {noun}…")
}

/// The cells before a group header's icon.
const INDENT: u16 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Mode {
    Normal,
    Thought,
    Tool,
}

/// A group row's view: its header, and its children while open or not grouped.
#[derive(Clone)]
pub struct GroupView(Rc<Inner>);

struct Inner {
    app: App,
    theme: Live,
    settings: Rc<Settings>,
    events: Events,
    root: View,
    header: View,
    body: View,
    /// The root group's permission-blocked rows, below it even when it is closed (`PendingEntries`).
    outside: View,
    level: usize,
    /// The group shown, and its name for the expanded groups.
    id: RefCell<Option<(GroupId, String)>>,
    kind: Cell<Option<Kind>>,
    hover: Cell<bool>,
    /// The header that is mounted, so a hover only recolors it.
    painted: RefCell<Option<(Header, Painted)>>,
    /// The header shows and the body below it is open.
    open: Cell<bool>,
    children: RefCell<Vec<(ChildKey, Child)>>,
    outside_children: RefCell<Vec<(ChildKey, Child)>>,
    /// The latest thought's title (`latest`), kept while the next thought has none yet.
    latest: RefCell<Option<String>>,
}

#[derive(Clone, PartialEq)]
struct Header {
    icon: &'static str,
    label: String,
    spinner: bool,
    color: HeaderColor,
}

#[derive(Clone, Copy, PartialEq)]
enum HeaderColor {
    Muted,
    Tools,
    Base,
    /// Finished reasoning: warning, dimmed unless hovered or open.
    Warning {
        open: bool,
    },
}

enum Painted {
    Done { icon: Text, label: Text },
    Spinner(Spinner),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ChildKey {
    Entry(Mode, MessageKey, Option<Part>),
    Group(GroupId),
}

#[derive(Clone, Copy)]
enum ChildSpec<'a> {
    Entry(&'a Spec),
    Group(&'a Group),
}

impl<'a> From<&'a Node> for ChildSpec<'a> {
    fn from(node: &'a Node) -> Self {
        match node {
            Node::Entry(spec) => Self::Entry(spec),
            Node::Group(group) => Self::Group(group),
        }
    }
}

impl ChildKey {
    fn new(node: ChildSpec<'_>, mode: Mode, level: usize) -> Option<Self> {
        match node {
            ChildSpec::Entry(spec) => entry_ref(spec).map(|(message, part)| Self::Entry(mode, message, part)),
            ChildSpec::Group(group) => group.id(level).map(Self::Group),
        }
    }
}

enum Child {
    Row(Box<Row>),
    Thought(Thought),
    Group(GroupView),
}

impl GroupView {
    pub fn new(cx: &Context<'_>, level: usize) -> Self {
        let header = View::new(cx.app).padding_edge(Edge::Left, INDENT);
        let body = View::new(cx.app).column().shrink(0.0);
        let outside = View::new(cx.app).column().shrink(0.0);
        let root = View::new(cx.app).column().shrink(0.0).child(&header).child(&body).child(&outside);
        let inner = Rc::new(Inner {
            app: cx.app.clone(),
            theme: cx.tui.live_theme(),
            settings: cx.groups.clone(),
            events: cx.events.clone(),
            root,
            header,
            body,
            outside,
            level,
            id: RefCell::default(),
            kind: Cell::default(),
            hover: Cell::new(false),
            painted: RefCell::default(),
            open: Cell::new(false),
            children: RefCell::default(),
            outside_children: RefCell::default(),
            latest: RefCell::default(),
        });
        inner.header.mouse_pointer(MousePointer::POINTER).on_click(bind!(inner, |inner, cx, _| {
            if cx.app().selected_text().is_some_and(|text| !text.is_empty()) {
                return;
            }
            let (Some((group, id)), Some(kind)) = (inner.id.borrow().clone(), inner.kind.get()) else { return };
            let open = inner.settings.expanded(&id, kind);
            inner.settings.expanded.borrow_mut().insert(id, !open);
            // Keep a compact activity header anchored when its body opens or closes.
            let held = (kind == Kind::Activity).then_some(group);
            inner.events.send(RowEvent::Toggled { held, closed: inner.body_rows() });
        }));
        if level == 0 {
            // Later than the header's, so both have this layout round's places.
            inner.body.on_resize(bind!(inner, |inner, _, _| inner.events.send(RowEvent::Placed)));
        }
        inner.header.on_hover(bind!(inner, |inner, _, hovered| {
            inner.hover.set(hovered);
            inner.paint_color();
        }));
        Self(inner)
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    /// The open group's header and where it is: its top and the bottom of its body, on screen.
    pub fn open(&self) -> Option<Open> {
        self.open_at(None)
    }

    /// The open group crosses the sticky header's line in the scroll content.
    pub(super) fn open_across(&self, origin: f64, line: f64) -> Option<Open> {
        self.open_at(Some((origin, line)))
    }

    fn open_at(&self, line: Option<(f64, f64)>) -> Option<Open> {
        let inner = &self.0;
        if !inner.open.get() {
            return None;
        }
        let group = inner.id.borrow().as_ref()?.0;
        let painted = inner.painted.borrow();
        let header = &painted.as_ref()?.0;
        let (top, body) = (inner.header.rect(), inner.body.rect());
        let end = body.screen_y + f64::from(body.height);
        // Observe the same geometry in order, but don't copy a header that won't be shown.
        let crosses = line.is_none_or(|(origin, line)| top.screen_y - origin < line && end - origin > line);
        crosses.then(|| Open {
            group,
            header: header.clone(),
            top: top.screen_y,
            end,
            x: top.screen_x + f64::from(INDENT),
        })
    }

    /// Closes the group, as a click on its header does, without holding its line.
    pub fn close(&self) {
        let inner = &self.0;
        let Some((_, id)) = inner.id.borrow().clone() else { return };
        inner.settings.expanded.borrow_mut().insert(id, false);
        inner.events.send(RowEvent::Toggled { held: None, closed: inner.body_rows() });
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        let inner = &self.0;
        inner.paint_color();
        let (children, outside) = (inner.children.borrow(), inner.outside_children.borrow());
        for (_, child) in children.iter().chain(outside.iter()) {
            match child {
                Child::Row(row) => row.restyle_body(cx),
                Child::Thought(thought) => thought.restyle(cx),
                Child::Group(group) => group.restyle(cx),
            }
        }
    }

    pub fn update(&self, cx: &Context<'_>, group: &Group, completed: bool) {
        self.render(cx, group, completed, &group.pending, true);
    }

    /// Renders `group` without the rows in `pending`; `completed` is what its parent passes down. The root group
    /// shows the pending rows after it (`outside`).
    fn render(&self, cx: &Context<'_>, group: &Group, completed: bool, pending: &[Spec], outside: bool) {
        let inner = &self.0;
        let id = group.id(inner.level);
        inner.kind.set(Some(group.kind));
        let expanded = id.is_some_and(|id| inner.settings.group_expanded(id, &cx.lookup));
        if inner.id.borrow().as_ref().map(|(shown, _)| *shown) != id {
            *inner.id.borrow_mut() = id.map(|id| (id, id.name(&cx.lookup)));
        }
        let grouped = inner.settings.grouped(group.kind, cx.hide_thinking);
        let (header, mode) = match group.kind {
            Kind::Reasoning => self.reasoning(cx, group, completed, expanded, grouped),
            Kind::Exploration => self.exploration(cx, group, completed, expanded, grouped, pending),
            Kind::Activity => self.activity(cx, group, completed, expanded, pending),
            Kind::Instructions => self.instructions(cx, group, expanded),
        };
        inner.open.set(header.is_some() && mode.is_some());
        inner.paint(header);
        let children = mode.map_or(&[][..], |_| &group.children[..]);
        inner.body.margin_edge(Edge::Top, if group.kind == Kind::Activity && mode.is_some() { 1 } else { 0 });
        inner.body.gap(if group.kind == Kind::Activity { 1 } else { 0 });
        let indent = if mode == Some(Mode::Thought) {
            3
        } else if inner.open.get() && cx.content >= 40 {
            2
        } else {
            0
        };
        inner.body.padding_edge(Edge::Left, indent);
        let body_cx = cx.indented(indent);
        inner.children(
            &inner.body,
            &inner.children,
            &body_cx,
            children.iter().map(ChildSpec::from),
            mode.unwrap_or(Mode::Normal),
            completed,
            pending,
        );
        let outside = if outside { pending } else { &[] };
        inner.children(
            &inner.outside,
            &inner.outside_children,
            cx,
            outside.iter().map(ChildSpec::Entry),
            Mode::Normal,
            completed,
            &[],
        );
    }

    fn reasoning(
        &self,
        cx: &Context<'_>,
        group: &Group,
        completed: bool,
        expanded: bool,
        grouped: bool,
    ) -> (Option<Header>, Option<Mode>) {
        let mut last = None;
        let mut count = 0;
        let mut total = -0.0_f64;
        group.each_thought(cx.lookup, &mut |message, part| {
            if !reasoning::visible(&part.text) {
                return;
            }
            count += 1;
            last = Some((message, part));
            if grouped
                && let Some(time) = &part.time
                && let Some(completed) = time.completed
            {
                total += (completed - time.created).max(0.0);
            }
        });
        let Some((message, part)) = last else { return (None, None) };
        if !grouped {
            return (None, Some(Mode::Normal));
        }
        let mut latest = self.0.latest.borrow_mut();
        match reasoning::header_summary(&part.text) {
            Some(title) => *latest = Some(title),
            None if part.time.as_ref().and_then(|time| time.completed).is_some()
                || message.time.completed.is_some() =>
            {
                *latest = None
            }
            None => {}
        }
        let label = if completed {
            let mut label = "Thought".to_owned();
            if let (false, Some(title)) = (expanded, latest.as_ref()) {
                label.push_str(&format!(": {title}"));
            }
            if count > 1 {
                label.push_str(&format!(" · {count} steps"));
            }
            if total > 0.0 {
                label.push_str(&format!(" · {}", duration(total)));
            }
            label
        } else {
            match latest.as_ref() {
                Some(title) => format!("Thinking: {title}"),
                None => "Thinking".to_owned(),
            }
        };
        let header = Header {
            icon: opencode_ui::disclosure(expanded),
            label,
            spinner: !completed,
            color: if completed { HeaderColor::Warning { open: expanded } } else { HeaderColor::Base },
        };
        (Some(header), expanded.then_some(Mode::Thought))
    }

    fn exploration(
        &self,
        cx: &Context<'_>,
        group: &Group,
        completed: bool,
        expanded: bool,
        grouped: bool,
        pending: &[Spec],
    ) -> (Option<Header>, Option<Mode>) {
        if !grouped {
            return (None, Some(Mode::Normal));
        }
        let mut summary = Exploration::default();
        group.each_entry(&mut |spec| {
            if !pending.contains(spec)
                && let Spec::Part { message, part } = spec
                && let Some(tool) = tool(cx.lookup, *message, part)
            {
                summary.push(tool);
            }
        });
        if summary.used == 0 {
            return (None, None);
        }
        let completed = completed || !summary.running;
        let header = Header {
            icon: if completed { opencode_ui::disclosure(expanded) } else { "✱" },
            label: summary.label(completed),
            spinner: !completed,
            color: HeaderColor::Muted,
        };
        (Some(header), expanded.then_some(Mode::Tool))
    }

    fn activity(
        &self,
        cx: &Context<'_>,
        group: &Group,
        completed: bool,
        expanded: bool,
        pending: &[Spec],
    ) -> (Option<Header>, Option<Mode>) {
        let (items, files) = if group.size >= 128 {
            activity_items::<true>(group, cx.lookup, pending)
        } else {
            activity_items::<false>(group, cx.lookup, pending)
        };
        if files == 0
            && pending.is_empty()
            && let Some(failed) = finished_tools(&items)
        {
            let roots =
                items.iter().filter(|item| matches!(item, Activity::Tool(call) if parent(call).is_none())).count();
            let count = if roots == 0 { items.len() } else { roots };
            let header = Header {
                icon: if failed { "✗" } else { "✓" },
                label: format!("Инструменты · {count}  {}", opencode_ui::disclosure(expanded)),
                spinner: false,
                color: HeaderColor::Tools,
            };
            return (Some(header), expanded.then_some(Mode::Normal));
        }
        let (label, active) = activity_summary(&items, files, completed);
        if label.is_empty() {
            return (None, None);
        }
        let header = Header {
            icon: opencode_ui::disclosure(expanded),
            label,
            spinner: !expanded && active,
            color: HeaderColor::Muted,
        };
        (Some(header), expanded.then_some(Mode::Normal))
    }

    fn instructions(&self, cx: &Context<'_>, group: &Group, expanded: bool) -> (Option<Header>, Option<Mode>) {
        let mut files = HashSet::new();
        group.each_entry(&mut |spec| collect_instructions(cx, spec, &mut files));
        let files = files.len();
        let header = Header {
            icon: "◈",
            label: format!("Instructions: {files} {}", if files == 1 { "file" } else { "files" }),
            spinner: false,
            color: HeaderColor::Muted,
        };
        (Some(header), expanded.then_some(Mode::Normal))
    }

    pub(super) fn each_anchor(&self, visit: &mut impl FnMut(MessageKey, f64)) {
        let (children, outside) = (self.0.children.borrow(), self.0.outside_children.borrow());
        for (key, child) in children.iter().chain(outside.iter()) {
            match (key, child) {
                (ChildKey::Entry(_, message, _), Child::Row(row)) => visit(*message, row.wrapper.rect().screen_y),
                (ChildKey::Entry(_, message, _), Child::Thought(thought)) => {
                    visit(*message, thought.root.rect().screen_y)
                }
                (_, Child::Group(group)) => group.each_anchor(visit),
                _ => {}
            }
        }
    }
}

fn thought<'a>(
    index: Messages<'a>,
    spec: &Spec,
) -> Option<(&'a SessionMessageAssistant, &'a SessionMessageAssistantReasoning)> {
    let Spec::Part { message, part } = spec else { return None };
    let assistant = index.assistant(*message)?;
    match part.resolve(assistant)? {
        SessionMessageAssistantContentItem::Reasoning(part) => Some((assistant, part)),
        _ => None,
    }
}

fn collect_instructions<'a>(cx: &'a Context<'_>, spec: &Spec, files: &mut HashSet<&'a str>) {
    if let Spec::Message(key) = spec {
        for path in instruction_path_refs(cx.message(*key)) {
            files.insert(path);
        }
    }
}

impl Inner {
    /// The rows below the header that the open body and its margin take, which closing the group takes away.
    fn body_rows(&self) -> f32 {
        if !self.open.get() {
            return 0.0;
        }
        let (header, body) = (self.header.rect(), self.body.rect());
        (body.screen_y - header.screen_y) as f32 + body.height - header.height
    }

    fn paint(&self, header: Option<Header>) {
        self.header.visible(header.is_some());
        let Some(header) = header else {
            self.header.clear();
            *self.painted.borrow_mut() = None;
            return;
        };
        paint_header(&self.app, &self.header, &self.painted, header, (&self.theme.get(), self.hover.get()), true);
    }

    fn paint_color(&self) {
        recolor(&self.painted, &self.theme.get(), self.hover.get());
    }

    /// Mounts `nodes` in `target` in order, reusing the children in `store` that are still there, and leaves out
    /// the rows in `pending` (`Children`).
    #[allow(clippy::too_many_arguments)]
    fn children<'a>(
        &self,
        target: &View,
        store: &RefCell<Vec<(ChildKey, Child)>>,
        cx: &Context<'_>,
        nodes: impl Iterator<Item = ChildSpec<'a>>,
        mode: Mode,
        completed: bool,
        pending: &[Spec],
    ) {
        // Use the same filtered stream for completion lookahead and mounting.
        let mut nodes =
            nodes.filter(|node| !matches!(node, ChildSpec::Entry(spec) if pending.contains(spec))).peekable();
        let mut children = store.borrow_mut();
        // Common in-order updates need no index. If the prefix diverges, index the remaining old
        // children once instead of searching a shrinking suffix for every new key.
        let mut old = std::mem::take(&mut *children).into_iter().peekable();
        let mut by_key = HashMap::new();
        let mut indexed = Vec::new();
        let mut reorder = false;
        let mut append_at = None;
        while let Some(node) = nodes.next() {
            let level = self.level + 1;
            let Some(key) = ChildKey::new(node, mode, level) else { continue };
            let existing = if !reorder && old.peek().is_some_and(|(other, _)| *other == key) {
                old.next()
            } else if !reorder && old.peek().is_none() {
                append_at.get_or_insert(children.len());
                None
            } else {
                if !reorder {
                    reorder = true;
                    // Link repeated keys in original order and keep the original detach order.
                    for (at, item) in old.by_ref().rev().enumerate() {
                        indexed.push((by_key.insert(item.0, at), Some(item)));
                    }
                }
                by_key.remove(&key).and_then(|at| {
                    let (next, item) = &mut indexed[at];
                    if let Some(next) = *next {
                        by_key.insert(key, next);
                    }
                    item.take()
                })
            };
            let (key, child) = match existing {
                Some(existing) => existing,
                None => {
                    let child = match node {
                        ChildSpec::Entry(_) if mode == Mode::Thought => Child::Thought(Thought::new(cx)),
                        ChildSpec::Entry(spec) => {
                            let row = Row::new(cx, spec);
                            row.wrapper.margin_edge(Edge::Top, 0);
                            Child::Row(Box::new(row))
                        }
                        ChildSpec::Group(_) => Child::Group(GroupView::new(cx, level)),
                    };
                    (key, child)
                }
            };
            match (&child, node) {
                (Child::Row(row), ChildSpec::Entry(spec)) => row.update(cx, spec),
                (Child::Thought(view), ChildSpec::Entry(spec)) => {
                    if let Some((message, part)) = thought(cx.lookup, spec) {
                        view.update(message, part, cx.conceal);
                    }
                }
                (Child::Group(view), ChildSpec::Group(group)) => {
                    // A nested group closes when its parent did, when anything but a pending row follows it, or
                    // when every thought in it finished.
                    let completed = completed
                        || nodes.peek().is_some()
                        || (group.kind == Kind::Reasoning && group.thoughts_done(cx.lookup));
                    view.render(cx, group, completed, pending, false);
                }
                _ => {}
            }
            children.push((key, child));
        }
        for (_, child) in old.chain(indexed.into_iter().rev().filter_map(|(_, item)| item)) {
            child_root(&child).detach();
        }
        // Content changes and tail edits don't move the surviving prefix. Clearing it would detach every row.
        let start = if reorder {
            target.clear();
            0
        } else {
            append_at.unwrap_or(children.len())
        };
        for (_, child) in &children[start..] {
            target.add(child_root(child));
        }
    }
}

/// Paints `header` into `view` for the hover state, unless `painted` holds it already, when only its color changes.
/// With `fill` the label takes the rest of the row; without, it is as wide as its text.
fn paint_header(
    app: &App,
    view: &View,
    painted: &RefCell<Option<(Header, Painted)>>,
    header: Header,
    look: (&Theme, bool),
    fill: bool,
) {
    if painted.borrow().as_ref().is_some_and(|(shown, _)| *shown == header) {
        return recolor(painted, look.0, look.1);
    }
    let fg = header_color(look.0, header.color, look.1);
    view.clear();
    let shown = if header.spinner {
        let spinner = Spinner::new(app).color(fg).label(header.label.clone());
        view.add(&View::new(app).row().child(&spinner));
        Painted::Spinner(spinner)
    } else {
        let icon =
            Text::new(app, header.icon).selectable(false).width(2).shrink(0.0).fg(header_icon(look.0, &header, fg));
        let label = Text::new(app, header.label.clone()).selectable(false).grow(if fill { 1.0 } else { 0.0 }).fg(fg);
        view.add(&View::new(app).row().child(&icon).child(&label));
        Painted::Done { icon, label }
    };
    *painted.borrow_mut() = Some((header, shown));
}

/// Paints what `painted` holds again in its color for the hover state.
fn recolor(painted: &RefCell<Option<(Header, Painted)>>, theme: &Theme, hover: bool) {
    let painted = painted.borrow();
    let Some((header, painted)) = painted.as_ref() else { return };
    let fg = header_color(theme, header.color, hover);
    match painted {
        Painted::Done { icon, label } => {
            icon.fg(header_icon(theme, header, fg));
            label.fg(fg);
        }
        Painted::Spinner(spinner) => spinner.set_color(fg),
    }
}

fn header_icon(theme: &Theme, header: &Header, fg: Color) -> Color {
    match header.icon {
        "✓" => theme.text.feedback.success.base,
        "✗" => theme.text.feedback.error.base,
        _ => fg,
    }
}

fn header_color(theme: &Theme, color: HeaderColor, hover: bool) -> Color {
    match color {
        HeaderColor::Tools if !hover => theme.text.feedback.info.base,
        HeaderColor::Tools => theme.text.base,
        HeaderColor::Muted if hover => theme.text.base,
        HeaderColor::Muted => theme.text.muted,
        HeaderColor::Base => theme.text.base,
        HeaderColor::Warning { open } if hover || open => theme.text.feedback.warning.base,
        HeaderColor::Warning { .. } => theme.text.feedback.warning.base.with_alpha(153),
    }
}

/// `color`, opaque, so the row beneath the line does not show through. A theme that follows the terminal (`system`)
/// can leave a surface transparent, and a transparent cell keeps the glyph under it; the line then takes the terminal's
/// own background, which hides what is under it as a solid colour does.
fn opaque(color: Color) -> Color {
    if color.a == u8::MAX { color } else { Color::default_with(color.r, color.g, color.b) }
}

/// The pinned line's surface: raised above the rows, whose blocks sit on `raised.base`, and a step higher on hover.
fn stuck_surface(theme: &Theme, hover: bool) -> Color {
    opaque(if hover { theme.background.raised.max } else { theme.background.raised.high })
}

/// An open group's header and where it is on screen ([`GroupView::open`]).
pub struct Open {
    pub group: GroupId,
    header: Header,
    /// The header's top line, and where its icon starts.
    pub top: f64,
    pub x: f64,
    /// The line after the body.
    pub end: f64,
}

/// A one-line copy of an open group's header over the transcript's first line, while the real header is above the
/// view and its body reaches into it. It paints what the header paints, on a raised surface with a rule after the
/// label, so it reads as pinned above the rows; the whole line hovers as one.
pub struct Stuck(Rc<StuckInner>);

struct StuckInner {
    app: App,
    theme: Live,
    root: View,
    /// The header's icon and label.
    line: View,
    /// From the label to the right edge.
    rule: View,
    painted: RefCell<Option<(Header, Painted)>>,
    hover: Cell<bool>,
    group: Cell<Option<GroupId>>,
    /// The left padding that lines the copy up with the header.
    indent: Cell<f64>,
}

impl Stuck {
    pub fn new(app: &App, theme: Live) -> Self {
        let line = View::new(app).shrink(0.0);
        let rule = View::new(app).height(1).grow(1.0).margin_edge(Edge::Left, 1).border_sides(Sides::TOP);
        let root = View::new(app)
            .absolute()
            .position(Edge::Top, 0)
            .position(Edge::Left, 0)
            .position(Edge::Right, 0)
            .height(1)
            .row()
            .z_index(1)
            .mouse_pointer(MousePointer::POINTER)
            .visible(false)
            .child(&line)
            .child(&rule);
        let inner = Rc::new(StuckInner {
            app: app.clone(),
            theme,
            root,
            line,
            rule,
            painted: RefCell::default(),
            hover: Cell::new(false),
            group: Cell::new(None),
            indent: Cell::new(-1.0),
        });
        inner.root.on_hover(bind!(inner, |inner, _, hovered| {
            inner.hover.set(hovered);
            inner.root.bg(stuck_surface(&inner.theme.get(), hovered));
            recolor(&inner.painted, &inner.theme.get(), hovered);
        }));
        let stuck = Self(inner);
        stuck.restyle();
        stuck
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    /// The group whose header the line shows.
    pub fn group(&self) -> Option<GroupId> {
        self.0.group.get()
    }

    /// Shows `open`'s header, its left edge `indent` cells into the line, or hides the line.
    pub fn show(&self, open: Option<(Open, f64)>) {
        let inner = &self.0;
        inner.group.set(open.as_ref().map(|(open, _)| open.group));
        inner.root.visible(open.is_some());
        let Some((open, indent)) = open else { return };
        if inner.indent.replace(indent) != indent {
            inner.root.padding_edge(Edge::Left, indent.max(0.0) as f32);
        }
        // A scroll calls this on every move; only a changed header paints.
        if inner.painted.borrow().as_ref().is_some_and(|(shown, _)| *shown == open.header) {
            return;
        }
        let look = (&inner.theme.get(), inner.hover.get());
        paint_header(&inner.app, &inner.line, &inner.painted, open.header, look, false);
    }

    pub fn restyle(&self) {
        let inner = &self.0;
        let theme = inner.theme.get();
        inner.root.bg(stuck_surface(&theme, inner.hover.get()));
        inner.rule.border_color(theme.border.base);
        recolor(&inner.painted, &theme, inner.hover.get());
    }
}

fn child_root(child: &Child) -> &View {
    match child {
        Child::Row(row) => &row.wrapper,
        Child::Thought(thought) => &thought.root,
        Child::Group(group) => group.root(),
    }
}

struct Thought {
    root: View,
    bar: View,
    markdown: Markdown,
    source: reasoning::ShownStream,
    streaming: Cell<bool>,
}

impl Thought {
    fn new(cx: &Context<'_>) -> Self {
        let markdown =
            opencode_ui::markdown::view(cx.app, cx.theme, cx.thinking_syntax, cx.renderers, cx.conceal, true)
                .colors(thought_colors(cx.theme));
        let bar = View::new(cx.app)
            .border(BorderStyle::Heavy)
            .border_sides(Sides::LEFT)
            .border_color(cx.theme.decrease(&cx.theme.background.raised.base, 1))
            .padding_edge(Edge::Left, 1)
            .child(&markdown);
        let root = View::new(cx.app).margin_edge(Edge::Top, 1).shrink(0.0).child(&bar);
        Self { root, bar, markdown, source: reasoning::ShownStream::default(), streaming: Cell::new(true) }
    }

    fn restyle(&self, cx: &Context<'_>) {
        self.bar.border_color(cx.theme.decrease(&cx.theme.background.raised.base, 1));
        opencode_ui::markdown::restyle(&self.markdown, cx.theme, thought_colors(cx.theme), cx.thinking_syntax);
    }

    fn update(&self, message: &SessionMessageAssistant, part: &SessionMessageAssistantReasoning, conceal: bool) {
        let text = part.text.trim();
        self.root.visible(reasoning::visible(text));
        self.markdown.conceal(conceal);
        let (content, tail) = self.markdown.with_markdown(|current| self.source.project(text, current));
        reasoning::paint_prepared(&self.markdown, content, tail, self.streaming.get());
        let streaming =
            part.time.as_ref().and_then(|time| time.completed).is_none() && message.time.completed.is_none();
        if self.streaming.replace(streaming) != streaming {
            self.markdown.streaming(streaming);
        }
    }
}

fn thought_colors(theme: &Theme) -> opentui::widget::MarkdownColors {
    opentui::widget::MarkdownColors { text: theme.text.muted, ..opencode_ui::markdown::colors(theme) }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn messages(value: serde_json::Value) -> Vec<SessionMessageInfo> {
        serde_json::from_value(value).unwrap()
    }

    fn tool(id: &str, name: &str) -> serde_json::Value {
        json!({
            "type": "tool", "id": id, "name": name,
            "state": { "status": "completed", "input": {}, "content": [] },
            "time": { "created": 1, "completed": 2 },
        })
    }

    /// Messages outside the store are keyed by their positions.
    fn part(message: u32, part: Part) -> Spec {
        Spec::Part { message: MessageKey(message), part }
    }

    /// One assistant message with a tool call for each ID.
    fn calls(ids: &[&str]) -> Vec<SessionMessageInfo> {
        let content: Vec<_> = ids.iter().map(|id| tool(id, "read")).collect();
        messages(json!([{
            "id": "msg_1", "type": "assistant", "agent": "build",
            "model": { "providerID": "p", "id": "m" }, "time": { "created": 1 }, "content": content,
        }]))
    }

    #[test]
    fn reasoning_header_visits_ordered_and_irregular_groups_exactly() {
        let content: Vec<_> = (0..300).flat_map(|n| [
            json!({"type":"text","text":""}),
            json!({"type":"reasoning","text":if n % 3 == 0 {"[REDACTED]"} else {"thought"},
                "time":{"created":n,"completed":if n % 5 == 0 {None} else {Some(n+1)}}}),
        ]).collect();
        let list = messages(json!([{
            "id":"msg_1", "type":"assistant", "agent":"build",
            "model":{"providerID":"p","id":"m"},"time":{"created":1},"content":content,
        }]));
        let index = Messages::of(&list);
        for ordinals in [
            (0..320).collect::<Vec<_>>(),
            (0..300).step_by(2).collect(),
            (0..300).rev().collect(),
            (0..300).map(|n| n/2).collect(),
            (0..30).collect(),
        ] {
            let mut group = Group::new(Kind::Reasoning);
            for ordinal in ordinals {
                group.push(part(0, Part::Reasoning(ordinal)), &[]);
            }
            let mut expected = Vec::new();
            group.each_entry(&mut |spec| {
                if let Some((_, part)) = thought(index, spec) {
                    expected.push(part as *const _);
                }
            });
            let mut actual = Vec::new();
            group.each_thought(index, &mut |_, part| actual.push(part as *const _));
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn wide_activity_resolves_mixed_reasoning_in_exact_depth_first_order() {
        let mut content = Vec::new();
        let mut rows = Vec::new();
        for ordinal in 0..300 {
            content.push(json!({"type":"text","text":""}));
            content.push(json!({
                "type":"reasoning","text":if ordinal % 7 == 0 {" "} else {"thought"},
                "time":{"created":1,"completed":if ordinal == 299 {None} else {Some(2)}},
            }));
            if ordinal % 7 != 0 {
                rows.push(part(0, Part::Reasoning(ordinal)));
            }
            let index = content.len();
            content.push(tool(&format!("call_{ordinal}"), if ordinal % 2 == 0 {"read"} else {"shell"}));
            rows.push(part(0, Part::Tool(index)));
        }
        rows.push(Spec::Message(MessageKey(1)));
        rows.push(part(2, Part::Reasoning(0)));
        let assistant = |id: &str| json!({
            "id":id,"type":"assistant","agent":"build",
            "model":{"providerID":"p","id":"m"},"time":{"created":1},"content":content,
        });
        let list = messages(json!([
            assistant("m1"),
            {"id":"instruction","type":"synthetic","text":"","description":"Instructions",
                "metadata":{"instruction":{"paths":["/a","/b","/a"]}},"time":{"created":1}},
            assistant("m2"),
        ]));
        let index = Messages::of(&list);
        let mut specs = project(rows, index, Verbosity::Low);
        partition_pending(&mut specs, &HashSet::from(["call_20","call_21"]), index);
        let Spec::Group(group) = &mut specs[0] else { panic!("activity group") };
        assert_eq!(group.kind, Kind::Activity);
        assert!(group.size >= 128);
        // Include user-visible valid but nonmonotone/duplicate lookups, a
        // missing ordinal, and then another valid ordinal after exhaustion.
        for (key, ordinal) in [(0,0),(0,299),(0,1),(2,usize::MAX),(2,2),(2,2),(0,2)] {
            group.push(part(key, Part::Reasoning(ordinal)), &[Kind::Reasoning]);
        }
        let (old, files) = activity_items::<false>(group, index, &group.pending);
        let (new, next_files) = activity_items::<true>(group, index, &group.pending);
        assert_eq!((files, next_files), (2,2));
        assert_eq!(old.len(), new.len());
        assert!(old.iter().zip(&new).all(|(old, new)| match (old, new) {
            (Activity::Thought(a, b), Activity::Thought(c, d)) => std::ptr::eq(*a, *c) && std::ptr::eq(*b, *d),
            (Activity::Tool(a), Activity::Tool(b)) => std::ptr::eq(*a, *b),
            _ => false,
        }));
        assert_eq!(activity_summary(&old, files, false), activity_summary(&new, next_files, false));
        assert_eq!(activity_summary(&old, files, true), activity_summary(&new, next_files, true));
    }

    #[test]
    fn long_reasoning_group_walks_ordinals_including_hidden_parts() {
        let mut content = Vec::new();
        for ordinal in 0..300 {
            content.push(json!({"type": "text", "text": ""}));
            content.push(json!({
                "type": "reasoning", "text": if ordinal % 2 == 0 { "thought" } else { "" },
                "time": { "created": 1, "completed": if ordinal == 298 { None } else { Some(2) } },
            }));
        }
        let list = messages(json!([{
            "id": "msg_1", "type": "assistant", "agent": "build",
            "model": { "providerID": "p", "id": "m" }, "time": { "created": 1 }, "content": content,
        }]));
        let index = Messages::of(&list);
        for end in [280, 300] {
            let mut group = Group::new(Kind::Reasoning);
            for ordinal in (0..end).step_by(2) {
                group.push(part(0, Part::Reasoning(ordinal)), &[]);
            }
            let original = group.children.iter().all(|node| matches!(node, Node::Entry(spec) if reasoning_done(spec, index)));
            assert_eq!(consecutive_thoughts_done(&group.children, index), Some(original));
            assert_eq!(group.thoughts_done(index), original);
            let Spec::Group(group) = group.finish(false, index) else { panic!("group") };
            assert_eq!(group.completed, original);
        }
        let mut group = Group::new(Kind::Reasoning);
        for ordinal in (0..280).rev().step_by(2) {
            group.push(part(0, Part::Reasoning(ordinal)), &[]);
        }
        assert_eq!(consecutive_thoughts_done(&group.children, index), None);
        assert!(group.thoughts_done(index));
    }

    #[test]
    fn non_grouped_projection_keeps_its_rows_buffer() {
        let mut rows = Vec::with_capacity(8);
        rows.extend((0..6).map(|index| Spec::Footer(MessageKey(index))));
        let storage = rows.as_ptr();
        let result = project(rows, Messages::of(&[]), Verbosity::Low);
        assert_eq!(storage, result.as_ptr());
        assert_eq!(result, (0..6).map(|index| Spec::Footer(MessageKey(index))).collect::<Vec<_>>());
    }

    #[test]
    fn adjacent_reads_and_thoughts_group_and_text_breaks_them() {
        let list = messages(json!([
            { "id": "msg_1", "type": "user", "text": "hi", "time": { "created": 1 } },
            {
                "id": "msg_2", "type": "assistant", "agent": "build",
                "model": { "providerID": "p", "id": "m" }, "time": { "created": 1 },
                "content": [
                    { "type": "reasoning", "text": "a", "time": { "created": 1, "completed": 2 } },
                    { "type": "reasoning", "text": "b", "time": { "created": 2, "completed": 3 } },
                    tool("call_1", "read"), tool("call_2", "grep"), tool("call_3", "shell"),
                    { "type": "text", "text": "done" },
                ],
            },
        ]));
        let rows = vec![
            Spec::Message(MessageKey(0)),
            part(1, Part::Reasoning(0)),
            part(1, Part::Reasoning(1)),
            part(1, Part::Tool(2)),
            part(1, Part::Tool(3)),
            part(1, Part::Tool(4)),
            part(1, Part::Text(0)),
        ];
        let medium = project(rows.clone(), Messages::of(&list), Verbosity::Medium);
        let kinds: Vec<_> = medium
            .iter()
            .map(|spec| match spec {
                Spec::Group(group) => format!("{:?}:{}", group.kind, group.size),
                _ => "row".to_owned(),
            })
            .collect();
        assert_eq!(kinds, ["row", "Reasoning:2", "Exploration:2", "row", "row"]);
        let Spec::Group(reasoning) = &medium[1] else { unreachable!() };
        assert!(reasoning.completed);
        let id = reasoning.id(0).unwrap();
        assert_eq!(id.name(&Messages::of(&list)), "msg_2\u{1f}reasoning:0\u{1f}reasoning\u{1f}0");

        let low = project(rows, Messages::of(&list), Verbosity::Low);
        assert_eq!(low.len(), 3);
        let Spec::Group(activity) = &low[1] else { unreachable!() };
        assert_eq!((activity.kind, activity.size), (Kind::Activity, 5));
        assert!(matches!(&activity.children[0], Node::Group(group) if group.kind == Kind::Reasoning));
        assert!(matches!(&activity.children[2], Node::Entry(_)));
    }

    #[test]
    fn closed_groups_weigh_one_and_open_ones_their_children() {
        let settings = Settings::new(&Info::default());
        let list = calls(&["a", "b"]);
        let lookup = Messages::of(&list);
        let group = Spec::Group(Group {
            kind: Kind::Exploration,
            children: vec![Node::Entry(part(0, Part::Tool(0))), Node::Entry(part(0, Part::Tool(1)))],
            size: 2,
            completed: true,
            pending: Vec::new(),
        });
        assert_eq!(settings.weights(std::slice::from_ref(&group), true, &lookup), [1]);
        let Spec::Group(inner) = &group else { unreachable!() };
        settings.expanded.borrow_mut().insert(inner.id(0).unwrap().name(&lookup), true);
        assert_eq!(settings.weights(std::slice::from_ref(&group), true, &lookup), [3]);
        settings.grouping.set(false);
        assert_eq!(settings.weights(std::slice::from_ref(&group), true, &lookup), [2]);
        assert_eq!(rows_before(&[1, 3, 1, 1], 4, 4), 1);
        assert_eq!(rows_before(&[1, 3, 1, 1], 4, 40), 0);
    }

    #[test]
    fn mixed_activity_labels_count_nested_calls() {
        let tools: Vec<SessionMessageAssistantTool> = ["read", "read", "grep", "glob", "webfetch"]
            .iter()
            .enumerate()
            .map(|(index, name)| serde_json::from_value(tool(&format!("c{index}"), name)).unwrap())
            .collect();
        let refs: Vec<_> = tools.iter().collect();
        assert_eq!(exploration_label(&refs, true), "Explored: 2 reads, 2 searches, 1 fetch");
        assert_eq!(exploration_label(&refs[..1], false), "Exploring: 1 read");
        let items: Vec<_> = tools.iter().map(Activity::Tool).collect();
        assert_eq!(activity_summary(&items, 1, true), ("2 reads, 3 tools, 1 instruction".to_owned(), false));
    }

    #[test]
    fn pending_tools_go_last_in_exploration_and_are_recorded_in_activity() {
        let list = calls(&["a", "b", "c"]);
        let entry = |index: usize| Node::Entry(part(0, Part::Tool(index)));
        let group = |kind| {
            Spec::Group(Group {
                kind,
                children: (0..3).map(entry).collect(),
                size: 3,
                completed: false,
                pending: Vec::new(),
            })
        };
        let mut specs = vec![group(Kind::Exploration), group(Kind::Activity)];
        partition_pending(&mut specs, &HashSet::from(["a", "b"]), Messages::of(&list));
        let Spec::Group(exploration) = &specs[0] else { unreachable!() };
        assert_eq!(exploration.children, [entry(2), entry(0), entry(1)]);
        let pending = vec![part(0, Part::Tool(0)), part(0, Part::Tool(1))];
        assert_eq!(exploration.pending, pending);
        // Activity groups keep their order.
        let Spec::Group(activity) = &specs[1] else { unreachable!() };
        assert_eq!(activity.children, [entry(0), entry(1), entry(2)]);
        assert_eq!(activity.pending, pending);
    }
}
