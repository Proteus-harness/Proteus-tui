//! Agent, model, variant, and usage labels below the prompt.

use std::cell::Cell;
use std::sync::Arc;

use opencode_api::generated::{
    AgentInfo, CommandInfo, ConfigEntry, ConfigEntryDocumentInfoModel, ModelInfo, ModelRef, ProviderID, ProviderInfo,
};
use opencode_store::location::{Catalog as Read, Location};
use opencode_store::{Data, Parts, State, Task};
use opencode_ui::theme::Theme;
use opentui::prelude::*;
use unicode_width::UnicodeWidthStr;

use super::editor::Mode;

const READS: [Read; 6] = [Read::Agent, Read::Model, Read::Provider, Read::Config, Read::Command, Read::Vcs];

#[derive(Debug, Default)]
pub struct Catalog {
    pub agents: Arc<[AgentInfo]>,
    pub models: Arc<[ModelInfo]>,
    pub providers: Arc<[ProviderInfo]>,
    /// Server commands, for `/name args` submits.
    pub commands: Arc<[CommandInfo]>,
    pub branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub provider_id: String,
    pub model_id: String,
    pub variant: Option<String>,
}

impl Choice {
    pub fn model_ref(&self) -> ModelRef {
        ModelRef {
            id: self.model_id.clone(),
            provider_id: ProviderID(self.provider_id.clone()),
            variant: self.variant.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Selection {
    pub agent: AgentInfo,
    pub model: Option<Choice>,
}

pub fn sync(data: &Data, location: &Location) -> Vec<Task<()>> {
    READS.iter().map(|read| data.catalog_sync(*read, Some(location))).collect()
}

impl Catalog {
    /// What [`Catalog::read`] reads of a location.
    pub const READS: Parts = Parts::catalogs(&[Read::Agent, Read::Model, Read::Provider, Read::Command, Read::Vcs]);

    /// The same lists and branch as `other`. A list not read yet is a new empty one each time.
    pub fn same(&self, other: &Self) -> bool {
        fn same<T>(one: &Arc<[T]>, other: &Arc<[T]>) -> bool {
            Arc::ptr_eq(one, other) || one.is_empty() && other.is_empty()
        }
        same(&self.agents, &other.agents)
            && same(&self.models, &other.models)
            && same(&self.providers, &other.providers)
            && same(&self.commands, &other.commands)
            && self.branch == other.branch
    }

    /// The catalog of `location` once its agents and models are read (`promptDisplay` waits for
    /// both); the rest only label the selection.
    pub fn read(state: &State, location: &Location) -> Option<Self> {
        let data = state.location(Some(location))?;
        Some(Self {
            agents: data.agent.clone()?,
            models: data.model.clone()?,
            providers: data.provider.clone().unwrap_or_default(),
            commands: data.command.clone().unwrap_or_default(),
            branch: data.vcs.as_ref().and_then(|vcs| vcs.branch.current.clone()),
        })
    }

    pub fn available(&self, choice: &Choice) -> bool {
        self.info(&choice.provider_id, &choice.model_id).is_some()
    }

    fn info(&self, provider: &str, model: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|info| info.provider_id.as_str() == provider && info.id == model)
    }

    pub(super) fn model_display(&self, choice: Option<&Choice>) -> (String, String, Option<String>) {
        let Some(choice) = choice else { return ("Модель не выбрана".into(), "Proteus".into(), None) };
        let provider = self
            .providers
            .iter()
            .find(|provider| provider.id.as_str() == choice.provider_id)
            .map_or_else(|| choice.provider_id.clone(), |provider| provider.name.clone());
        let info = self.info(&choice.provider_id, &choice.model_id);
        let model = info.map_or_else(|| format!("{} (unavailable)", choice.model_id), |info| info.name.clone());
        // A default label is for display only. The submitted model still omits an unset level.
        let variant = info
            .filter(|info| info.variants.iter().any(|v| !v.id.is_empty() && v.id != "default"))
            .map(|_| choice.variant.as_deref().unwrap_or("auto").to_owned());
        (model, provider, variant)
    }

    pub fn color(&self, theme: &Theme, id: &str) -> Option<Color> {
        let choice = self.agents.iter().filter(|agent| !agent.hidden).enumerate().find(|(_, agent)| agent.id.as_str() == id);
        if let Some(color) =
            choice.and_then(|(_, agent)| agent.color.as_ref()).and_then(|color| Color::parse(color.as_str()))
        {
            return Some(color);
        }
        let colors = theme.agent_palette();
        (!colors.is_empty()).then(|| colors[choice.map_or(0, |(index, _)| index) % colors.len()])
    }
}

/// The last config document that sets `model`.
pub(crate) fn configured(entries: &[ConfigEntry]) -> Option<Choice> {
    entries.iter().rev().find_map(|entry| match entry {
        ConfigEntry::Document(document) => match document.info.model.as_ref()? {
            ConfigEntryDocumentInfoModel::String(value) => {
                let (provider, model) = value.0.split_once('/')?;
                Some(Choice { provider_id: provider.to_owned(), model_id: model.to_owned(), variant: None })
            }
            ConfigEntryDocumentInfoModel::Object(value) => Some(Choice {
                provider_id: value.provider_id.clone(),
                model_id: value.model.clone(),
                variant: value.variant.clone(),
            }),
            ConfigEntryDocumentInfoModel::Unknown(_) => None,
        },
        _ => None,
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Display {
    pub agent: Option<String>,
    pub auto: bool,
    pub model: String,
    pub provider: String,
    pub variant: Option<String>,
    /// Remaining workspace allowance and its warning severity for the selected model.
    pub limit: Option<(String, bool)>,
}

/// Individual widgets keep hit testing in terminal cells, including after a resize or a wide glyph.
#[derive(Clone, Copy)]
pub(super) enum Field {
    Model,
    Provider,
    Effort,
}

impl Field {
    pub(super) const ALL: [Self; 3] = [Self::Model, Self::Provider, Self::Effort];

    pub(super) fn command(self) -> &'static str {
        match self {
            Self::Model | Self::Provider => "model.list",
            Self::Effort => "variant.list",
        }
    }
}

pub struct Row {
    root: View,
    prefix: Text,
    model: Text,
    provider: Text,
    separator: Text,
    effort: Text,
    limit: Text,
    /// The row's own width once laid out: beside the session tabs the prompt is narrower than the terminal.
    measured: Cell<Option<u16>>,
}

impl Row {
    pub fn new(app: &App) -> Self {
        let label = || Text::new(app, "").wrap(WrapMode::None).truncate(true).shrink(0.0).visible(false);
        let button = || label().mouse_pointer(MousePointer::POINTER).selectable(false);
        let prefix = label();
        let model = button().min_width(0).shrink(1.0);
        let provider = button().margin_edge(Edge::Left, 1);
        let separator = label().set_text("·").margin_edge(Edge::Left, 1).margin_edge(Edge::Right, 1);
        let effort = button().bold();
        let limit = label().margin_edge(Edge::Left, 2);
        let root = View::new(app)
            .row()
            .height(2)
            .shrink(0.0)
            .overflow(Overflow::Hidden)
            .padding_edge(Edge::Top, 1)
            .child(&prefix)
            .child(&model)
            .child(&provider)
            .child(&separator)
            .child(&effort)
            .child(&limit);
        Self { root, prefix, model, provider, separator, effort, limit, measured: Cell::new(None) }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub(super) fn label(&self, field: Field) -> &Text {
        match field {
            Field::Model => &self.model,
            Field::Provider => &self.provider,
            Field::Effort => &self.effort,
        }
    }

    pub(super) fn hover(&self, field: Field, hovered: bool) {
        let style = if matches!(field, Field::Effort) { Attributes::BOLD } else { Attributes::NONE };
        self.label(field).attributes(if hovered { style | Attributes::UNDERLINE } else { style });
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        for field in Field::ALL {
            self.label(field).mouse_pointer(opencode_ui::click_pointer(enabled));
            if !enabled {
                self.hover(field, false);
            }
        }
    }

    /// Records the width the row was laid out at; true when it changed.
    pub fn measure(&self, width: u16) -> bool {
        self.measured.replace(Some(width)) != Some(width)
    }

    pub fn set(&self, theme: &Theme, mode: Mode, display: &Display, highlight: Color, terminal_width: u16) {
        let width = self.measured.get().map_or_else(
            || usize::from(terminal_width).saturating_sub(if terminal_width < 44 { 9 } else { 13 }),
            usize::from,
        );
        let layout = match mode {
            Mode::Shell => Display { agent: Some("Shell".into()), ..Display::default() },
            Mode::Normal if display.agent.is_none() => Display::default(),
            Mode::Normal => layout(width, terminal_width, display),
        };
        let mut prefix = Vec::new();
        if let Some(agent) = layout.agent {
            prefix.push(agent.fg(highlight));
            if layout.auto {
                prefix.extend([" ".fg(Color::TRANSPARENT), "auto".fg(theme.text.muted)]);
            }
            if !layout.model.is_empty() {
                prefix.push(" · ".fg(theme.text.muted));
            }
        }
        self.prefix.visible(!prefix.is_empty()).set_text(prefix);
        self.model.visible(!layout.model.is_empty()).fg(theme.text.base).set_text(layout.model);
        self.provider.visible(!layout.provider.is_empty()).fg(theme.text.muted).set_text(layout.provider);
        self.separator.visible(layout.variant.is_some()).fg(theme.text.muted);
        self.effort.visible(layout.variant.is_some());
        if let Some(level) = layout.variant {
            self.effort.fg(theme.text.feedback.warning.base).set_text(level);
        }
        self.limit.visible(layout.limit.is_some());
        if let Some((limit, danger)) = layout.limit {
            let color = if danger { theme.text.feedback.error.base } else { theme.text.muted };
            self.limit.fg(color).set_text(limit);
        }
    }
}

fn layout(width: usize, terminal_width: u16, display: &Display) -> Display {
    let mut row = display.clone();
    if terminal_width < 44 {
        row.agent = None;
        row.auto = false;
        row.provider.clear();
    }
    if flat(&row).width() <= width {
        return row;
    }
    if row.auto {
        row.auto = false;
        if flat(&row).width() <= width {
            return row;
        }
    }
    row.provider.clear();
    // Leave the model and effort reachable even in a narrow split pane.
    let prefix = row.agent.as_ref().map_or(0, |agent| agent.width() + 3);
    let level = row.variant.as_ref().map_or(0, |name| name.width() + 3);
    let limit = row.limit.as_ref().map_or(0, |(label, _)| label.width() + 2);
    let minimum = row.model.width().min(9);
    let mut room = width;
    if prefix + minimum + level + limit <= room {
        room -= prefix;
    } else {
        row.agent = None;
    }
    if minimum + level + limit <= room {
        room -= limit;
    } else {
        row.limit = None;
    }
    if let Some(name) = &row.variant {
        if room < 5 {
            row.variant = None;
        } else {
            // One cell per action plus the separator is the smallest useful pair.
            let level = truncate(name, (room - 3).saturating_sub(row.model.width().min(4)).max(1));
            room -= level.width() + 3;
            row.variant = Some(level);
        }
    }
    row.model = truncate(&row.model, room);
    row
}

fn flat(layout: &Display) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(agent) = &layout.agent {
        parts.push(agent);
    }
    if layout.auto {
        parts.push("auto");
    }
    if !layout.model.is_empty() {
        if layout.agent.is_some() {
            parts.push("·");
        }
        parts.push(&layout.model);
    }
    if !layout.provider.is_empty() {
        parts.push(&layout.provider);
    }
    if let Some(variant) = &layout.variant {
        parts.push("·");
        parts.push(variant);
    }
    let mut text = parts.join(" ");
    if let Some((limit, _)) = &layout.limit {
        text.push_str(&format!("  {limit}"));
    }
    text
}

/// `Locale.truncateWidth(text, width)` with the trailing space before `…` dropped.
fn truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_owned();
    }
    // A printable ASCII prefix reaches the first overflow at exactly `width` bytes.
    let end = if text.as_bytes().get(..width).is_some_and(|bytes| bytes.iter().all(|byte| (b' '..=b'~').contains(byte)))
    {
        width - 1
    } else {
        // Measure the original prefixes: a combining mark or CRLF can change the width of an earlier scalar.
        text.char_indices()
            .find_map(|(at, ch)| (text[..at + ch.len_utf8()].width() + 1 > width).then_some(at))
            .unwrap_or(text.len())
    };
    format!("{}…", text[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(model: &str, provider: &str, variant: Option<&str>) -> Display {
        Display {
            agent: Some("Build".into()),
            auto: false,
            model: model.into(),
            provider: provider.into(),
            variant: variant.map(str::to_owned),
            limit: None,
        }
    }

    #[test]
    fn layout_drops_the_provider_before_it_truncates_the_model() {
        let full = display("Claude Sonnet", "OpenCode / Anthropic", Some("high"));
        assert_eq!(layout(80, 100, &full).provider, "OpenCode / Anthropic");
        // A provider name is shown whole or not at all, never cut at a " / " inside it.
        for width in 0..80 {
            let provider = layout(width, 100, &full).provider;
            assert!(provider.is_empty() || provider == "OpenCode / Anthropic", "{width}: {provider}");
        }
        assert_eq!(layout(30, 100, &full).provider, "");
        let narrow = layout(18, 100, &full);
        assert_eq!(flat(&narrow), "Claude Son… · high");
        assert_eq!(layout(30, 40, &full).agent, None);
        // `auto` goes first.
        let auto = Display { auto: true, ..full };
        assert!(layout(80, 100, &auto).auto);
        let tight = layout(flat(&auto).width() - 1, 100, &auto);
        assert!(!tight.auto);
        assert_eq!(tight.provider, "OpenCode / Anthropic");
    }

    #[test]
    fn layout_keeps_the_limit_and_counts_it() {
        let full = Display {
            limit: Some(("$5 left".into(), false)),
            ..display("Claude Sonnet", "OpenCode / Anthropic", Some("high"))
        };
        assert_eq!(flat(&full), "Build · Claude Sonnet OpenCode / Anthropic · high  $5 left");
        // The provider and profile label go before the remaining limit does.
        assert_eq!(layout(40, 100, &full).provider, "");
        let narrow = layout(30, 100, &full);
        assert_eq!(flat(&narrow), "Claude Sonnet · high  $5 left");
        assert_eq!(narrow.limit, full.limit);
    }

    #[test]
    fn exact_contextual_prefix_with_whitespace_and_selectors() {
        assert_eq!(truncate("model  end", 7), "model…");
        assert_eq!(truncate("a bΔ", 3), "a…");
        assert_eq!(truncate("♥️y", 2), "♥…");
        assert_eq!(truncate("a\r\nz", 2), "a…");
        assert_eq!(truncate("東京", 2), "…");
        assert_eq!(truncate("x…", 2), "x…");
    }

    #[test]
    fn narrow_metadata_keeps_the_two_click_targets_in_bounds() {
        for model in ["Claude Sonnet", "Модель", "東京"] {
            for level in ["auto", "persistent", "высокий"] {
                let full = display(model, "provider", Some(level));
                for terminal in [40, 100] {
                    for width in 0..80 {
                        let shown = layout(width, terminal, &full);
                        assert!(flat(&shown).width() <= width, "{width} {shown:?}");
                        if width >= 5 {
                            assert!(!shown.model.is_empty() && shown.variant.is_some(), "{width} {shown:?}");
                        }
                    }
                }
            }
        }
    }
}
