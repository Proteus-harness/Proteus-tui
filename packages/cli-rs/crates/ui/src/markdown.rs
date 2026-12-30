//! Transcript Markdown with syntax-theme styles for markup spans.

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use opentui::prelude::*;
use opentui::syntax::{SyntaxTheme, filetype_for_info_string};
use opentui::sys;
use opentui::widget::{
    CodeBlock, InlineContext, InlineSpan, Markdown, MarkdownColors, MarkdownExtension, MarkdownTableOptions,
    MarkdownTableStyle,
};

use crate::theme::Theme;

/// Renders a fenced code block instead of the default code view, or returns `None` to keep it. See
/// [`Markdown::code_block_renderer`].
pub type CodeBlockRenderer = Rc<dyn Fn(&CodeBlock<'_>) -> Option<AnyWidget>>;

/// Pure predicate telling whether a completed fence draws a custom view (`true`) or falls back
/// to the code view (`false`) at terminal `width`, without calling any plugin renderer.
pub type CodeBlockDraws = Rc<dyn Fn(&str, u16) -> bool>;

/// How a fenced or indented code block behaves for unmounted Find counting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeBlockKind {
    /// Rendered as code (no custom renderer, or a static built-in renderer fell back to code).
    Code,
    /// Drawn as a custom view by a built-in client renderer (Mermaid, LaTeX): zero code matches,
    /// evaluated statically without mounting or calling a plugin.
    Drawn,
    /// Claimed by a third-party plugin renderer whose decision requires a real mount.
    Dynamic,
}

/// Renders inline math's TeX as one row of spans, or returns `None` to show the TeX as typed.
pub type InlineMathRenderer = Rc<dyn Fn(&str) -> Option<Vec<Span<'static>>>>;

/// The code-block renderers plugins register, such as LaTeX and Mermaid: the Rust form of the TUI plugins'
/// `renderNode` (`plugins.markdown()`), and the inline math renderer. Empty until a plugin registers one.
#[derive(Clone, Default)]
pub struct CodeBlockRenderers {
    blocks: Vec<(String, CodeBlockRenderer, Option<CodeBlockDraws>)>,
    math: Option<InlineMathRenderer>,
}

impl CodeBlockRenderers {
    /// Renders fences of `language` with `render`. A later registration for the same language replaces it.
    pub fn register(&mut self, language: impl Into<String>, render: CodeBlockRenderer) {
        self.register_entry(language.into(), render, None);
    }

    /// Renders fences of `language` with `render`, pairing a pure static `draws` predicate (used by
    /// built-in Mermaid and LaTeX renderers so Find counts unmounted blocks without mounting them).
    pub fn register_with_static(
        &mut self,
        language: impl Into<String>,
        render: CodeBlockRenderer,
        draws: CodeBlockDraws,
    ) {
        self.register_entry(language.into(), render, Some(draws));
    }

    fn register_entry(&mut self, language: String, render: CodeBlockRenderer, draws: Option<CodeBlockDraws>) {
        self.blocks.retain(|(key, _, _)| *key != language);
        self.blocks.push((language, render, draws));
    }

    /// Renders inline math with `render`, replacing an earlier one. A [`view`] with an inline math renderer parses
    /// Markdown math: `$…$` and `\(…\)` reach `render`, and `$$…$$` and `\[…\]` the code-block renderer of `math`.
    pub fn register_math(&mut self, render: InlineMathRenderer) {
        self.math = Some(render);
    }

    /// Returns the custom code-block renderer registered for `language`, if any.
    pub fn get(&self, language: &str) -> Option<&CodeBlockRenderer> {
        let language = filetype_for_info_string(language).unwrap_or_else(|| language.to_owned());
        self.blocks.iter().find(|(key, _, _)| *key == language).map(|(_, render, _)| render)
    }

    /// Classifies `language` / `code` at terminal `width` without invoking any plugin renderer.
    pub fn classify(&self, language: &str, code: &str, width: u16) -> CodeBlockKind {
        let language = filetype_for_info_string(language).unwrap_or_else(|| language.to_owned());
        let Some((_, _, draws)) = self.blocks.iter().find(|(key, _, _)| *key == language) else {
            return CodeBlockKind::Code;
        };
        match draws {
            Some(draws) if draws(code, width) => CodeBlockKind::Drawn,
            Some(_) => CodeBlockKind::Code,
            None => CodeBlockKind::Dynamic,
        }
    }
}

/// Makes `hook` the inline hook of a [`view`] made with `renderers`, after the inline math renderer's own.
pub fn inline_hook(
    markdown: &Markdown,
    renderers: &CodeBlockRenderers,
    hook: impl Fn(Vec<InlineSpan>, &InlineContext<'_>) -> Vec<InlineSpan> + 'static,
) {
    let math = renderers.math.clone();
    markdown.inline_hook(move |spans, cx| {
        let spans = match &math {
            Some(math) => math_spans(math, spans, cx),
            None => spans,
        };
        hook(spans, cx)
    });
}

/// Each inline math span as `math` renders it, in the span's style under the renderer's own. TeX that does not
/// render shows as typed, with its delimiters. With markers shown (no conceal), math keeps its source, as other
/// markup does.
fn math_spans(math: &InlineMathRenderer, spans: Vec<InlineSpan>, cx: &InlineContext<'_>) -> Vec<InlineSpan> {
    if !cx.conceal || spans.iter().all(|span| span.math.is_none()) {
        return spans;
    }
    // Math spans come in source order, so each one's typed form is searched for after the previous one.
    let mut from = 0;
    let mut shown = Vec::with_capacity(spans.len());
    for mut span in spans {
        let Some(tex) = span.math.as_deref() else {
            shown.push(span);
            continue;
        };
        let typed = typed_math(cx.source, tex, from);
        from = typed.as_ref().map_or(from, |typed| typed.1);
        let rendered = math(tex).filter(|pieces| pieces.iter().any(|piece| !piece.content.is_empty()));
        let Some(rendered) = rendered else {
            if let Some((text, _)) = typed {
                span.span.content = text.to_owned().into();
            }
            shown.push(span);
            continue;
        };
        let base = span.span.style;
        // Each emitted piece replaces this field. Keep only the inline metadata
        // when it clones the math span.
        span.span = Span::raw("");
        shown.extend(rendered.into_iter().map(|piece| {
            let style = Style {
                fg: piece.style.fg.or(base.fg),
                bg: piece.style.bg.or(base.bg),
                attributes: base.attributes.union(piece.style.attributes),
            };
            let mut inline = span.clone();
            inline.span = Span::styled(piece.content, style);
            inline
        }));
    }
    shown
}

/// OpenTUI's math spans hold the TeX without its delimiters, so TeX that does not render takes them back from the
/// block's source: the first `$…$` or `\(…\)` around it at or after byte `from`, and the byte after it.
fn typed_math<'a>(source: &'a str, tex: &str, from: usize) -> Option<(&'a str, usize)> {
    let rest = source.get(from..)?;
    // A nearby complete marker settles the earliest occurrence. In a paragraph
    // using one notation, this avoids searching to the end for the other one
    // on every span. Bound both the prefix and the number/size of comparisons.
    let probe = if tex.len() <= 256 { rest.floor_char_boundary(192) } else { 0 };
    let mut markers = rest[..probe].match_indices(['$', '\\']);
    for (at, marker) in markers.by_ref().take(8) {
        let (open, close) = if marker == "$" { ("$", "$") } else { ("\\(", "\\)") };
        if exact_math(&rest[at..], tex, open, close) {
            let end = at + open.len() + tex.len() + close.len();
            return Some((&rest[at..end], from + end));
        }
    }

    let fallback = markers.next().map_or(probe, |(at, _)| at);
    let tail = &rest[fallback..];
    let find = |marker, open: &str, close: &str, before| {
        let start = tail[..before].find(marker)?;
        let len = open.len() + tex.len() + close.len();
        if exact_math(&tail[start..], tex, open, close) {
            return Some((start, len));
        }
        // A nonmatching candidate can be skipped; use the original substring
        // search for later candidates, not repeated partial TeX comparisons.
        let pattern = format!("{open}{tex}{close}");
        tail[start + 1..].find(&pattern).map(|at| (start + 1 + at, len))
    };
    let dollar = find('$', "$", "$", tail.len());
    // The other form matters only if its opener precedes the first dollar match.
    let alternate = find('\\', "\\(", "\\)", dollar.map_or(tail.len(), |(at, _)| at));
    dollar.into_iter().chain(alternate).min_by_key(|(at, _)| *at).map(|(at, len)| {
        let start = fallback + at;
        (&rest[start..start + len], from + start + len)
    })
}

fn exact_math(text: &str, tex: &str, open: &str, close: &str) -> bool {
    text.strip_prefix(open).and_then(|tail| tail.strip_prefix(tex)).is_some_and(|tail| tail.starts_with(close))
}

/// The widget's colors from the TUI theme's `markdown` tokens, for the parts the syntax theme leaves unstyled. The
/// widget colors bold text with `emphasis` and the label of a link with `link`, so those take the tokens Core uses
/// for `markup.strong` and `markup.link.label`.
pub fn colors(theme: &Theme) -> MarkdownColors {
    let markdown = &theme.markdown;
    MarkdownColors {
        text: markdown.text,
        heading: markdown.heading,
        emphasis: markdown.strong,
        code: markdown.code,
        code_bg: theme.background.base,
        link: markdown.link_text,
        quote: markdown.block_quote,
        marker: markdown.list_item,
        rule: markdown.horizontal_rule,
    }
}

/// Markdown in the theme's colors with `TextPart`'s options: text styled and code fences highlighted by `syntax`
/// (see [`crate::code::syntax_theme`]), fences drawn by `renderers` where one is registered, and math parsed and
/// drawn when `renderers` has an inline math renderer, grid tables with one column of cell padding, markers
/// hidden when `conceal` (`session.markdown` is `rendered`), and incremental parsing while `streaming` (the message
/// has not completed). Stream text into it with [`Markdown::append`] or [`Markdown::set_markdown`], and call
/// [`Markdown::streaming`] with `false` once the message completes.
pub fn view(
    app: &App,
    theme: &Theme,
    syntax: &Arc<SyntaxTheme>,
    renderers: &CodeBlockRenderers,
    conceal: bool,
    streaming: bool,
) -> Markdown {
    let markdown = view_without_hook(app, theme, syntax, renderers, conceal, streaming);
    if renderers.math.is_some() {
        inline_hook(&markdown, renderers, |spans, _| spans);
    }
    markdown
}

/// [`view`] without its inline hook, for text that may never need one. With a hook, every changed paragraph is read
/// out of OpenTUI, passed through it and written back, and kept twice more to tell what changed; without, a paragraph
/// stays on OpenTUI's own path. Install the hook with [`inline_hook`] once [`may_hold_math`] holds for the text.
pub fn view_without_hook(
    app: &App,
    theme: &Theme,
    syntax: &Arc<SyntaxTheme>,
    renderers: &CodeBlockRenderers,
    conceal: bool,
    streaming: bool,
) -> Markdown {
    crate::grammars::register();
    let markdown = Markdown::new(app)
        .colors(view_colors(theme, syntax))
        .syntax_theme(syntax.clone())
        .scope_styles(true)
        .table_options(table(theme))
        .conceal(conceal)
        .streaming(streaming);
    for (language, render, _) in &renderers.blocks {
        let render = render.clone();
        markdown.code_block_renderer(language, move |block| render(block));
    }
    if renderers.math.is_some() {
        markdown.extensions(&[MarkdownExtension::Math]);
    }
    markdown
}

/// Whether `text` may hold inline math that `renderers` renders: the inline hook of a [`view`] draws `$…$` and
/// `\(…\)`, and nothing else. Block math reaches the `math` code-block renderer without it.
pub fn may_hold_math(text: &str, renderers: &CodeBlockRenderers) -> bool {
    renderers.math.is_some() && (text.contains('$') || text.contains("\\("))
}

/// The colors [`view`] gives its Markdown in `theme`: [`colors`] with Core's rule, the `conceal` scope's color, else
/// the text color.
pub fn view_colors(theme: &Theme, syntax: &SyntaxTheme) -> MarkdownColors {
    let rule = syntax.get("conceal").and_then(|style| style.fg).unwrap_or(theme.markdown.text);
    MarkdownColors { rule, ..colors(theme) }
}

/// Restyles a [`view`] for a new theme in place, as Core's Markdown follows its theme: the text and the code views
/// stay, and code keeps its highlight, so nothing is parsed again. Plugin fences render again and read the theme
/// themselves.
///
/// Updates the table border color to the new theme's `border.base`, repainting tables in place.
pub fn restyle(markdown: &Markdown, theme: &Theme, colors: MarkdownColors, syntax: &Arc<SyntaxTheme>) {
    // Each style Markdown takes builds its blocks again, and a custom block afresh: the first build is not the last.
    RESTYLING.set(true);
    markdown.colors(colors);
    RESTYLING.set(false);
    markdown.syntax_theme(syntax.clone()).table_options(table(theme));
}

thread_local! {
    static RESTYLING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether Markdown builds its blocks now for a [`restyle`] that builds them once more before it ends: a renderer
/// whose work is costly may leave a block to the code view now and draw it at the last build.
pub fn restyling() -> bool {
    RESTYLING.get()
}

/// Grid tables with one column of cell padding, bordered in `theme.border.base`.
fn table(theme: &Theme) -> MarkdownTableOptions {
    MarkdownTableOptions {
        style: MarkdownTableStyle::Grid,
        cell_padding_x: Some(1),
        border_color: Some(theme.border.base),
        ..MarkdownTableOptions::default()
    }
}

/// One searchable text block produced by OpenTUI's native Markdown engine (`ot_markdown_*`),
/// matching what [`Markdown`] renders without building any widgets or running layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShownBlock {
    /// A paragraph or heading after `inline_hook` (including inline math and caller hooks).
    Prose { top_index: usize, text: String },
    /// One GFM table cell after `inline_hook`.
    TableCell { top_index: usize, row: usize, total_rows: usize, text: String },
    /// A fenced or indented code block, classified as plain/fallback [`CodeBlockKind::Code`],
    /// statically drawn built-in [`CodeBlockKind::Drawn`], or third-party [`CodeBlockKind::Dynamic`].
    Code {
        top_index: usize,
        language: Option<String>,
        has_info: bool,
        kind: CodeBlockKind,
        source_range: Range<usize>,
        text: String,
    },
}

impl ShownBlock {
    /// The block's text before any custom code-block renderer replaces it.
    pub fn text(&self) -> &str {
        match self {
            Self::Prose { text, .. } | Self::TableCell { text, .. } | Self::Code { text, .. } => text,
        }
    }

    /// Whether a third-party plugin code-block renderer claims this block (requiring a real mount).
    pub fn is_dynamic_claimed(&self) -> bool {
        matches!(self, Self::Code { kind: CodeBlockKind::Dynamic, .. })
    }

    /// Whether any custom code-block renderer (built-in static or third-party) handles this block.
    pub fn has_custom_renderer(&self) -> bool {
        matches!(self, Self::Code { kind: CodeBlockKind::Drawn | CodeBlockKind::Dynamic, .. })
    }
}

/// Whether `app`'s session reports OSC 8 hyperlink support (same check `opentui::widget::Markdown` uses).
pub fn hyperlinks(app: &App) -> bool {
    app.session()
        .capabilities()
        .is_ok_and(|capabilities| capabilities.flags.contains(opentui::native::CapabilityFlags::HYPERLINKS))
}

/// Output of [`MarkdownParser::parse`]: every shown block in exact document preorder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedMarkdown {
    pub blocks: Vec<ShownBlock>,
}

/// Reusable handle to OpenTUI's native Markdown engine (`ot_markdown_*`) for extracting the exact
/// displayed text of Markdown documents without creating scene nodes, widgets, or layout.
pub struct MarkdownParser {
    doc: native::Doc,
}

const INLINE_SOURCE_BYTES: usize = 512;

impl MarkdownParser {
    /// Creates a parser bound to `app`'s native context.
    pub fn new(app: &App) -> opentui::Result<Self> {
        let flags = sys::OT_MD_CONCEAL | sys::OT_MD_HOOK;
        Ok(Self { doc: native::Doc::new(app.session().context().clone(), flags)? })
    }

    /// Parses `source` through the native Markdown engine using the same flags (`conceal`,
    /// `app.hyperlinks()`, `renderers.math`), inline math expansion, `inline` hook, and custom
    /// code-block claim checks as [`view`].
    pub fn parse(
        &mut self,
        app: &App,
        source: &str,
        renderers: &CodeBlockRenderers,
        conceal: bool,
        syntax: &SyntaxTheme,
        inline: impl FnMut(Vec<InlineSpan>, &InlineContext<'_>) -> Vec<InlineSpan>,
    ) -> ParsedMarkdown {
        self.parse_impl::<true>(app, source, renderers, conceal, syntax, inline)
    }

    /// Projects a document when the caller's inline transform only needs spans and whether
    /// they belong to a table cell. Math still receives its original source when it needs it.
    pub fn parse_spans(
        &mut self,
        app: &App,
        source: &str,
        renderers: &CodeBlockRenderers,
        conceal: bool,
        syntax: &SyntaxTheme,
        mut inline: impl FnMut(Vec<InlineSpan>, bool) -> Vec<InlineSpan>,
    ) -> ParsedMarkdown {
        self.parse_impl::<false>(app, source, renderers, conceal, syntax, |spans, cx| inline(spans, cx.table_cell))
    }

    fn parse_impl<const READ_SOURCE: bool>(
        &mut self,
        app: &App,
        source: &str,
        renderers: &CodeBlockRenderers,
        conceal: bool,
        syntax: &SyntaxTheme,
        mut inline: impl FnMut(Vec<InlineSpan>, &InlineContext<'_>) -> Vec<InlineSpan>,
    ) -> ParsedMarkdown {
        if source.is_empty() {
            return ParsedMarkdown::default();
        }
        let mut flags = sys::OT_MD_HOOK;
        if conceal {
            flags |= sys::OT_MD_CONCEAL;
        }
        if hyperlinks(app) {
            flags |= sys::OT_MD_HYPERLINKS;
        }
        if renderers.math.is_some() {
            flags |= sys::OT_MD_MATH;
        }
        if self.doc.set_flags(flags).is_err() {
            return ParsedMarkdown::default();
        }
        let Ok(blocks) = self.doc.parse(source) else {
            return ParsedMarkdown::default();
        };
        // Root-only documents have their displayed block positions in the native order already.
        let mut positions = Vec::new();
        let mut shown = Vec::new();
        let mut inline_source_buffer = [0; INLINE_SOURCE_BYTES];
        for (slot, block) in blocks.iter().enumerate() {
            let index = block.index as usize;
            let kind = u32::from(block.kind);
            let top_index = top_at(&mut positions, &blocks, slot, index, block.parent_index, kind);
            match kind {
                sys::OT_MD_TABLE_ROW => {
                    if let Some(parent) = positions.get_mut(block.parent_index as usize) {
                        let row = parent.row;
                        parent.row += 1;
                        positions[index].row = row;
                    }
                }
                sys::OT_MD_PARAGRAPH | sys::OT_MD_HEADING | sys::OT_MD_TABLE_CELL => {
                    let table_cell = kind == sys::OT_MD_TABLE_CELL;
                    let Some(spans) = self.doc.read_leaf_spans(block.index, conceal) else { continue };
                    // The source read is already cheap for short blocks. Keep the established allocation
                    // pattern for dense styled spans; skip it only for a large, sparse block whose hook
                    // explicitly has no source dependency.
                    let skip_source = !READ_SOURCE
                        && block.source_end_byte.saturating_sub(block.source_start_byte) >= 128 * 1024
                        && spans.len() <= 64
                        && !(conceal && renderers.math.is_some() && spans.iter().any(|span| span.math.is_some()));
                    let inline_source = if skip_source {
                        Cow::Borrowed("")
                    } else {
                        self.doc.read_source(block, &mut inline_source_buffer).unwrap_or_default()
                    };
                    let cx = InlineContext { source: &inline_source, conceal, syntax, table_cell };
                    let spans = match &renderers.math {
                        Some(math) if !skip_source => math_spans(math, spans, &cx),
                        _ => spans,
                    };
                    let mut spans = inline(spans, &cx);
                    let text = if let [span] = spans.as_mut_slice() {
                        match std::mem::take(&mut span.span.content) {
                            // Native leaf reads already own this text. Do not retain spare capacity from a hook.
                            Cow::Owned(text) if text.capacity() == text.len() => text,
                            content => content.as_ref().to_owned(),
                        }
                    } else {
                        let mut text = String::with_capacity(spans.iter().map(|span| span.span.content.len()).sum());
                        for span in &spans {
                            text.push_str(span.span.content.as_ref());
                        }
                        text
                    };
                    if table_cell {
                        let row_block = block.parent_index as usize;
                        let row = positions.get(row_block).map_or(0, |position| position.row as usize);
                        let table_block = blocks.get(row_block).map(|row| row.parent_index as usize).unwrap_or(0);
                        let total_rows = positions.get(table_block).map_or(1, |position| position.rows.max(1) as usize);
                        shown.push(ShownBlock::TableCell { top_index, row, total_rows, text });
                    } else {
                        shown.push(ShownBlock::Prose { top_index, text });
                    }
                }
                sys::OT_MD_CODE => {
                    let Some(code) = self.doc.read_leaf_text(block.index) else { continue };
                    let info =
                        source.get(block.info_start_byte as usize..block.info_end_byte as usize).unwrap_or_default();
                    let is_math = u32::from(block.flags) & sys::OT_MD_BLOCK_MATH != 0;
                    let name = if is_math { Some("math") } else { (!info.is_empty()).then_some(info) };
                    let language = name.and_then(filetype_for_info_string);
                    let kind = language
                        .as_deref()
                        .map_or(CodeBlockKind::Code, |lang| renderers.classify(lang, &code, app.size().0));
                    let start = (block.source_start_byte as usize).min(source.len());
                    let end = (block.source_end_byte as usize).clamp(start, source.len());
                    shown.push(ShownBlock::Code {
                        top_index,
                        language,
                        has_info: name.is_some(),
                        kind,
                        source_range: start..end,
                        text: code,
                    });
                }
                _ => {}
            }
        }
        ParsedMarkdown { blocks: shown }
    }
}

// The native count and indices are u32.
#[derive(Clone, Copy, Default)]
struct Position {
    top: u32,
    rows: u32,
    row: u32, // Next row on a table; assigned ordinal on a row.
}

fn top_at(
    positions: &mut Vec<Position>,
    blocks: &[sys::ot_markdown_block],
    slot: usize,
    index: usize,
    parent: u32,
    kind: u32,
) -> usize {
    if positions.is_empty() {
        if slot == index && parent == u32::MAX && !matches!(kind, sys::OT_MD_TABLE_ROW | sys::OT_MD_TABLE_CELL) {
            return slot;
        }
        // A descendant (or a noncanonical index) needs the full map. The root prefix
        // has already used the same indices and did not use table row counts.
        *positions = index_positions(blocks);
    }
    positions.get(index).map_or(0, |position| position.top as usize)
}

#[cold]
fn index_positions(blocks: &[sys::ot_markdown_block]) -> Vec<Position> {
    let mut positions = vec![Position::default(); blocks.len()];
    let mut top = 0;
    for (slot, block) in blocks.iter().enumerate() {
        if block.parent_index == u32::MAX {
            positions[slot].top = top;
            top += 1;
        } else if let Some(parent) = positions.get_mut(block.parent_index as usize) {
            if u32::from(block.kind) == sys::OT_MD_TABLE_ROW {
                parent.rows += 1;
            }
            positions[slot].top = parent.top;
        }
    }
    positions
}

/// Rewrites untagged code blocks (plain fenced blocks with empty info string and indented code
/// blocks) reported by [`MarkdownParser::parse`] so their opening fence carries `tag`, allowing
/// `Markdown::code_block_renderer(tag, ...)` to receive them without changing their code bytes.
/// Returns `None` when every code block already has an info string.
pub fn tag_untagged_code_blocks(source: &str, parsed: &ParsedMarkdown, tag: &str) -> Option<String> {
    let mut untagged: Vec<(&Range<usize>, &str)> = parsed
        .blocks
        .iter()
        .filter_map(|block| match block {
            ShownBlock::Code { has_info: false, source_range, text, .. } => Some((source_range, text.as_str())),
            _ => None,
        })
        .collect();
    if untagged.is_empty() {
        return None;
    }
    untagged.sort_by_key(|(range, _)| range.start);
    let mut out = String::with_capacity(source.len() + untagged.len() * (tag.len() + 16));
    let mut pos = 0usize;
    for (range, code) in untagged {
        if range.start < pos
            || range.end > source.len()
            || !source.is_char_boundary(range.start)
            || !source.is_char_boundary(range.end)
        {
            continue;
        }
        let slice = &source[range.start..range.end];
        if let Some(insert_at) = plain_fence_insert_offset(slice) {
            out.push_str(&source[pos..range.start]);
            out.push_str(&slice[..insert_at]);
            out.push_str(tag);
            out.push_str(&slice[insert_at..]);
        } else {
            let line_start = source[..range.start].rfind('\n').map_or(0, |index| index + 1);
            if line_start < pos {
                continue;
            }
            out.push_str(&source[pos..line_start]);
            write_fenced_indented(&mut out, source, line_start, range, code, tag);
        }
        pos = range.end;
    }
    out.push_str(&source[pos..]);
    Some(out)
}

/// If `slice` begins with a plain opening fence (` ``` ` or `~~~` with empty info string),
/// returns the byte offset inside `slice` right after the fence delimiter chars.
fn plain_fence_insert_offset(slice: &str) -> Option<usize> {
    let line_end = slice.find('\n').unwrap_or(slice.len());
    let first_line = slice[..line_end].strip_suffix('\r').unwrap_or(&slice[..line_end]);
    let mut rest = first_line;
    let mut offset = 0usize;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        let spaces = rest.len() - trimmed.len();
        if let Some(after) = trimmed.strip_prefix('>') {
            let skip = spaces + 1 + usize::from(after.starts_with(' '));
            offset += skip;
            rest = &rest[skip..];
            continue;
        }
        break;
    }
    let trimmed = rest.trim_start_matches(' ');
    let indent = rest.len() - trimmed.len();
    if indent > 3 {
        return None;
    }
    let marker = *trimmed.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&byte| byte == marker).count();
    if count < 3 || !trimmed[count..].trim().is_empty() {
        return None;
    }
    Some(offset + indent + count)
}

#[cfg(test)]
mod rewrite_code_tests {
    use super::*;

    #[test]
    fn span_only_projection_matches_source_hook_with_math_fallback() {
        let app = opentui::testing::TestApp::with_hyperlinks(96, 24);
        let theme = crate::theme::Catalog::default().load("opencode", crate::theme::ThemeMode::Dark).unwrap().theme;
        let syntax = crate::code::syntax_theme(&theme);
        let mut parser = MarkdownParser::new(app.app()).unwrap();
        let mut renderers = CodeBlockRenderers::default();
        renderers.register_math(Rc::new(|tex| (tex == "x").then(|| vec![Span::raw("rendered")])));
        let large = "plain words α 🧭 ".repeat(16_000);
        let sources = [
            format!("{large}\n\n**bold** [link](https://example.org) $x$ and $bad$"),
            format!("> {large}\n\n| A | B |\n| --- | --- |\n| $bad$ | $x$ |"),
            format!("**{large}** then \\(bad\\) and $x$"),
            "short $bad$ then $x$ and [link](https://example.test)".to_owned(),
        ];
        for conceal in [true, false] {
            for source in &sources {
                let mut full = Vec::new();
                let expected = parser.parse(app.app(), source, &renderers, conceal, &syntax, |spans, cx| {
                    full.push((spans.clone(), cx.table_cell));
                    assert!(!cx.source.is_empty());
                    spans
                });
                let mut span_only = Vec::new();
                let actual = parser.parse_spans(app.app(), source, &renderers, conceal, &syntax, |spans, cell| {
                    span_only.push((spans.clone(), cell));
                    spans
                });
                assert_eq!(actual, expected);
                assert_eq!(span_only, full);
            }
        }
    }

    #[test]
    fn tagged_indented_code_preserves_crlf_and_ticks_crossing_a_group() {
        let body = format!("{}{} suffix\r\n\n", "x".repeat(127), "\x60".repeat(9));
        let fence = "\x60".repeat(10);
        for prefix in ["", "> "] {
            let indent = format!("{prefix}    ");
            let source = body.split_inclusive('\n').map(|line| format!("{indent}{line}")).collect::<String>();
            let parsed = ParsedMarkdown {
                blocks: vec![ShownBlock::Code {
                    top_index: 0,
                    language: None,
                    has_info: false,
                    kind: CodeBlockKind::Code,
                    source_range: indent.len()..source.len(),
                    text: body.clone(),
                }],
            };
            let displayed_body = body.split_inclusive('\n').map(|line| format!("{prefix}{line}")).collect::<String>();
            let expected = format!("{prefix}{fence}tag\n{displayed_body}{prefix}{fence}\n");
            assert_eq!(tag_untagged_code_blocks(&source, &parsed, "tag"), Some(expected));
        }
    }

    #[test]
    fn a_final_line_without_newline_stays_before_the_closing_fence() {
        let mut out = String::new();
        write_fenced_indented(&mut out, "    alpha", 0, &(4..9), "alpha", "tag");
        assert_eq!(out, "\x60\x60\x60tag\nalpha\n\x60\x60\x60");
    }
}

/// Rewrites an indented code block at `range` (whose line starts at `line_start`) into a tagged
/// fenced code block carrying the exact same `code` bytes and container prefix.
fn write_fenced_indented(
    out: &mut String,
    source: &str,
    line_start: usize,
    range: &Range<usize>,
    code: &str,
    tag: &str,
) {
    let slice = &source[range.start..range.end];
    let line_end = source[line_start..range.end].find('\n').map_or(range.end, |rel| line_start + rel);
    let full_first = source[line_start..line_end].strip_suffix('\r').unwrap_or(&source[line_start..line_end]);
    let first = code.split('\n').next().unwrap_or_default();
    let code_first = first.strip_suffix('\r').unwrap_or(first);
    let raw_prefix = full_first.strip_suffix(code_first).unwrap_or(&source[line_start..range.start]);
    let container_prefix = strip_code_indent(raw_prefix);
    let mut max_ticks = 0usize;
    let mut run = 0usize;
    for group in code.as_bytes().chunks(128) {
        if group.len() == 128 && !group.contains(&b'`') {
            run = 0;
            continue;
        }
        for &byte in group {
            if byte == b'`' {
                run += 1;
                max_ticks = max_ticks.max(run);
            } else {
                run = 0;
            }
        }
    }
    let fence: String = std::iter::repeat_n('`', (max_ticks + 1).max(3)).collect();
    out.push_str(container_prefix);
    out.push_str(&fence);
    out.push_str(tag);
    out.push('\n');
    let body = code.strip_suffix('\n').unwrap_or(code);
    if container_prefix.is_empty() {
        // A top-level indented block needs no per-line prefix after it becomes fenced.
        out.push_str(body);
        out.push('\n');
    } else {
        for line in body.split('\n') {
            out.push_str(container_prefix);
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(container_prefix);
    out.push_str(&fence);
    if slice.ends_with('\n') {
        out.push('\n');
    }
}

/// Strips up to 4 columns of trailing code-block indentation (a single tab or up to 4 spaces).
fn strip_code_indent(prefix: &str) -> &str {
    if let Some(rest) = prefix.strip_suffix('\t') {
        return rest;
    }
    let mut rest = prefix;
    for _ in 0..4 {
        match rest.strip_suffix(' ') {
            Some(next) => rest = next,
            None => break,
        }
    }
    rest
}

#[allow(unsafe_code)]
mod native {
    use std::borrow::Cow;

    use opentui::native::Context;
    use opentui::style::{Attributes, Color, Span, Style};
    use opentui::sys;
    use opentui::widget::InlineSpan;

    // Large leaf text becomes the parser result, not long-lived native-read scratch.
    const DONATE_LEAF_BYTES: usize = 128 * 1024;

    pub(super) struct Doc {
        context: Context,
        handle: sys::ot_handle,
        flags: u32,
        bytes: Vec<u8>,
        chunks: Vec<sys::ot_styled_text_chunk>,
        spans: Vec<u32>,
        urls: Vec<u8>,
    }

    impl Drop for Doc {
        fn drop(&mut self) {
            // SAFETY: `self.context` keeps the native context alive and `self.handle` was created
            // on it by `ot_markdown_create` and is destroyed here once.
            let _ = unsafe { sys::ot_markdown_destroy(self.context.as_raw(), &self.handle) };
        }
    }

    impl Doc {
        pub(super) fn new(context: Context, flags: u32) -> opentui::Result<Self> {
            let options = make_options(flags);
            let mut handle = sys::ot_handle::default();
            // SAFETY: `context.as_raw()` is valid and both pointers reference stack structs.
            let status = unsafe { sys::ot_markdown_create(context.as_raw(), &options, &mut handle) };
            check("ot_markdown_create", status)?;
            Ok(Self {
                context,
                handle,
                flags,
                bytes: Vec::new(),
                chunks: Vec::new(),
                spans: Vec::new(),
                urls: Vec::new(),
            })
        }

        pub(super) fn set_flags(&mut self, flags: u32) -> opentui::Result<()> {
            if self.flags == flags {
                return Ok(());
            }
            let options = make_options(flags);
            let mut result = sys::ot_markdown_result::default();
            // SAFETY: `self.context` and `self.handle` are live on the UI thread.
            let status =
                unsafe { sys::ot_markdown_set_options(self.context.as_raw(), &self.handle, &options, &mut result) };
            check("ot_markdown_set_options", status)?;
            self.flags = flags;
            Ok(())
        }

        pub(super) fn parse(&mut self, source: &str) -> opentui::Result<Vec<sys::ot_markdown_block>> {
            let ctx = self.context.as_raw();
            let mut result = sys::ot_markdown_result::default();
            // Clear any prior document so consecutive identical inputs still report every block.
            // SAFETY: `ctx` and `self.handle` are live; empty slice with length 0 is valid.
            check("ot_markdown_set", unsafe {
                sys::ot_markdown_set(ctx, &self.handle, std::ptr::null(), 0, &mut result)
            })?;
            let mut drain = 0u32;
            // SAFETY: null buffer with capacity 0 queries count without writing.
            let _ = unsafe { sys::ot_markdown_read_changes(ctx, &self.handle, std::ptr::null_mut(), 0, &mut drain) };
            let len = u32::try_from(source.len()).map_err(|_| err("ot_markdown_set", sys::OT_INVALID_ARGUMENT))?;
            // SAFETY: `source.as_ptr()` is valid for `len` UTF-8 bytes.
            check("ot_markdown_set", unsafe {
                sys::ot_markdown_set(ctx, &self.handle, source.as_ptr(), len, &mut result)
            })?;
            // SAFETY: `ctx` and `self.handle` are live.
            check("ot_markdown_finish", unsafe { sys::ot_markdown_finish(ctx, &self.handle, &mut result) })?;
            let mut count = 0u32;
            // SAFETY: null buffer with capacity 0 queries the exact changed-block count.
            check("ot_markdown_read_changes", unsafe {
                sys::ot_markdown_read_changes(ctx, &self.handle, std::ptr::null_mut(), 0, &mut count)
            })?;
            if count == 0 {
                return Ok(Vec::new());
            }
            let mut blocks = vec![sys::ot_markdown_block::default(); count as usize];
            // SAFETY: `blocks` has `count` initialized slots and stays valid for the call.
            check("ot_markdown_read_changes", unsafe {
                sys::ot_markdown_read_changes(ctx, &self.handle, blocks.as_mut_ptr(), count, &mut count)
            })?;
            blocks.truncate(count as usize);
            Ok(blocks)
        }

        pub(super) fn read_leaf_text(&mut self, index: u32) -> Option<String> {
            self.read_leaf(index).ok()?;
            Some(if self.bytes.len() >= DONATE_LEAF_BYTES {
                source_text(std::mem::take(&mut self.bytes))
            } else {
                String::from_utf8_lossy(&self.bytes).into_owned()
            })
        }

        pub(super) fn read_leaf_spans(&mut self, index: u32, conceal: bool) -> Option<Vec<InlineSpan>> {
            self.read_leaf(index).ok()?;
            if self.bytes.len() >= DONATE_LEAF_BYTES
                && let ([chunk], [flags]) = (self.chunks.as_slice(), self.spans.as_slice())
                && chunk.byte_count as usize == self.bytes.len()
            {
                let text = source_text(std::mem::take(&mut self.bytes));
                return Some(vec![leaf_span(chunk, *flags, &self.urls, text, conceal)]);
            }
            let mut at = 0usize;
            let spans = self
                .chunks
                .iter()
                .zip(&self.spans)
                .map(|(chunk, flags)| {
                    let end = (at + chunk.byte_count as usize).min(self.bytes.len());
                    let text = String::from_utf8_lossy(&self.bytes[at..end]).into_owned();
                    at = end;
                    leaf_span(chunk, *flags, &self.urls, text, conceal)
                })
                .collect();
            Some(spans)
        }

        pub(super) fn read_source<'a>(
            &self,
            block: &sys::ot_markdown_block,
            scratch: &'a mut [u8; super::INLINE_SOURCE_BYTES],
        ) -> opentui::Result<Cow<'a, str>> {
            let ctx = self.context.as_raw();
            let read = |bytes, capacity| {
                let mut len = 0;
                // SAFETY: either a writable slice of at least capacity bytes or null for a zero-size query.
                let status =
                    unsafe { sys::ot_markdown_read_source(ctx, &self.handle, block.index, bytes, capacity, &mut len) };
                (status, len)
            };
            // A short native destination writes nothing. Use source offsets only to choose
            // whether to try the bounded buffer, never as the inline hook's source bytes.
            if block.source_end_byte.saturating_sub(block.source_start_byte) <= scratch.len() as u32 {
                let (status, len) = read(scratch.as_mut_ptr(), scratch.len() as u32);
                if status == sys::OT_OK
                    && let Some(bytes) = scratch.get(..len as usize)
                {
                    return Ok(String::from_utf8_lossy(bytes));
                }
            }
            let (status, len) = read(std::ptr::null_mut(), 0);
            check("ot_markdown_read_source", status)?;
            if len == 0 {
                return Ok(Cow::Borrowed(""));
            }
            let mut buf = vec![0u8; len as usize];
            let (status, len) = read(buf.as_mut_ptr(), len);
            check("ot_markdown_read_source", status)?;
            buf.truncate(len as usize);
            Ok(Cow::Owned(source_text(buf)))
        }

        fn read_leaf(&mut self, index: u32) -> opentui::Result<()> {
            let ctx = self.context.as_raw();
            let (mut bytes, mut chunks, mut urls) = (0u32, 0u32, 0u32);
            // SAFETY: null buffers with 0 capacities query exact sizes for leaf `index`.
            check("ot_markdown_read_leaf", unsafe {
                sys::ot_markdown_read_leaf(
                    ctx,
                    &self.handle,
                    index,
                    std::ptr::null_mut(),
                    0,
                    &mut bytes,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                    &mut chunks,
                    std::ptr::null_mut(),
                    0,
                    &mut urls,
                )
            })?;
            self.bytes.resize(bytes as usize, 0);
            self.chunks.resize(chunks as usize, sys::ot_styled_text_chunk::default());
            self.spans.resize(chunks as usize, 0);
            self.urls.resize(urls as usize, 0);
            if bytes + chunks + urls > 0 {
                // SAFETY: each scratch buffer was resized to at least its queried capacity.
                check("ot_markdown_read_leaf", unsafe {
                    sys::ot_markdown_read_leaf(
                        ctx,
                        &self.handle,
                        index,
                        self.bytes.as_mut_ptr(),
                        bytes,
                        &mut bytes,
                        self.chunks.as_mut_ptr(),
                        self.spans.as_mut_ptr(),
                        chunks,
                        &mut chunks,
                        self.urls.as_mut_ptr(),
                        urls,
                        &mut urls,
                    )
                })?;
                self.bytes.truncate(bytes as usize);
                self.chunks.truncate(chunks as usize);
                self.spans.truncate(chunks as usize);
                self.urls.truncate(urls as usize);
            }
            Ok(())
        }
    }

    fn leaf_span(
        chunk: &sys::ot_styled_text_chunk,
        flags: u32,
        urls: &[u8],
        text: String,
        conceal: bool,
    ) -> InlineSpan {
        let color = |flag: u32, raw: [u16; 4]| (chunk.flags & flag != 0).then(|| Color::from_raw(raw));
        let style = Style {
            fg: color(sys::OT_SCENE_TEXT_FOREGROUND, chunk.foreground),
            bg: color(sys::OT_SCENE_TEXT_BACKGROUND, chunk.background),
            attributes: Attributes::from_bits(chunk.attributes as u8),
        };
        let mut span = Span::styled(text, style);
        if chunk.flags & sys::OT_SCENE_TEXT_LINK != 0 {
            let start = (chunk.link_offset as usize).min(urls.len());
            let url_end = (start + chunk.link_byte_count as usize).min(urls.len());
            span = span.link(String::from_utf8_lossy(&urls[start..url_end]).into_owned());
        }
        let tex = span.content.as_ref();
        let (open, close) = if conceal {
            ("", "")
        } else if tex.starts_with('$') {
            ("$", "$")
        } else {
            ("\\(", "\\)")
        };
        let math = (flags & sys::OT_MD_SPAN_MATH != 0)
            .then(|| Some(tex.strip_prefix(open)?.strip_suffix(close)?.to_owned()))
            .flatten();
        let mut inline = InlineSpan::from(span);
        inline.code = flags & sys::OT_MD_SPAN_CODE != 0;
        inline.math = math;
        inline
    }

    // The native source is normally valid UTF-8 and already fills this buffer exactly.
    fn source_text(bytes: Vec<u8>) -> String {
        match String::from_utf8(bytes) {
            Ok(text) if text.capacity() == text.len() => text,
            Ok(text) => text.as_str().to_owned(),
            Err(invalid) => String::from_utf8_lossy(invalid.as_bytes()).into_owned(),
        }
    }

    #[test]
    fn source_text_keeps_lossy_and_spare_capacity_behavior() {
        for source in [&b""[..], &b"plain"[..], "ไทย🧭".as_bytes(), &b"bad\xFF\xFE"[..], &b"\xE2\x82"[..]] {
            let expected = String::from_utf8_lossy(source).into_owned();
            for bytes in [source.to_vec(), {
                let mut bytes = Vec::with_capacity(source.len() + 100);
                bytes.extend_from_slice(source);
                bytes
            }] {
                let text = source_text(bytes);
                assert_eq!(text, expected);
                assert_eq!(text.capacity(), expected.capacity());
            }
        }
    }

    #[test]
    fn large_native_leaf_donates_bytes_and_small_leaves_keep_scratch() {
        let app = opentui::testing::TestApp::new(96, 24);
        let flags = sys::OT_MD_CONCEAL | sys::OT_MD_HOOK;
        let mut doc = Doc::new(app.app().session().context().clone(), flags).unwrap();
        let body = "plain words α 🧭 ".repeat(16_000);
        let code = format!("\x60\x60\x60\n{body}\n\x60\x60\x60\n");
        let blocks = doc.parse(&code).unwrap();
        let block = blocks.iter().find(|block| u32::from(block.kind) == sys::OT_MD_CODE).unwrap();
        let text = doc.read_leaf_text(block.index).unwrap();
        assert_eq!(text.trim_end(), body.trim_end());
        assert_eq!(doc.bytes.capacity(), 0);
        let blocks = doc.parse(&body).unwrap();
        let paragraph = blocks.iter().find(|block| u32::from(block.kind) == sys::OT_MD_PARAGRAPH).unwrap();
        let spans = doc.read_leaf_spans(paragraph.index, true).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].span.content.trim_end(), body.trim_end());
        assert_eq!(doc.bytes.capacity(), 0);
        let blocks = doc.parse("small paragraph").unwrap();
        let paragraph = blocks.iter().find(|block| u32::from(block.kind) == sys::OT_MD_PARAGRAPH).unwrap();
        let spans = doc.read_leaf_spans(paragraph.index, true).unwrap();
        assert_eq!(spans[0].span.content, "small paragraph");
        assert!(doc.bytes.capacity() > 0 && doc.bytes.capacity() < DONATE_LEAF_BYTES);
    }

    fn make_options(flags: u32) -> sys::ot_markdown_options {
        sys::ot_markdown_options {
            struct_size: std::mem::size_of::<sys::ot_markdown_options>() as u32,
            abi_version: sys::OT_CONTEXT_ABI_VERSION,
            flags,
            syntax_style: sys::ot_handle::default(),
            ..Default::default()
        }
    }

    fn check(operation: &'static str, status: sys::ot_status) -> opentui::Result<()> {
        if status == sys::OT_OK { Ok(()) } else { Err(err(operation, status)) }
    }

    fn err(operation: &'static str, status: sys::ot_status) -> opentui::Error {
        opentui::Error::Native { operation, status: opentui::Status::from_code(status) }
    }
}

#[cfg(test)]
mod tests {
    use opencode_util::rng::SplitMix64;

    use super::typed_math;

    // Math typed in either form, between text that may hold the same TeX bare or a stray `$`: searching from where
    // the previous one ended finds each one, in order, with the delimiters it was typed with.
    #[test]
    fn typed_math_finds_each_span_in_source_order() {
        let mut rng = SplitMix64(23);
        let texes = ["x", "a+b", "\\frac{1}{2}", "x", "bad"];
        let fillers = ["", " ", " and ", " x costs $5 ", " a+b "];
        for _ in 0..2000 {
            let (mut source, mut typed) = (String::new(), Vec::new());
            for _ in 0..1 + rng.below(4) {
                source.push_str(fillers[rng.below(fillers.len() as u64) as usize]);
                let tex = texes[rng.below(texes.len() as u64) as usize];
                let text = if rng.below(2) == 0 { format!("${tex}$") } else { format!("\\({tex}\\)") };
                source.push_str(&text);
                typed.push((tex, text, source.len()));
            }
            source.push_str(fillers[rng.below(fillers.len() as u64) as usize]);
            let mut from = 0;
            for (tex, text, end) in typed {
                assert_eq!(typed_math(&source, tex, from), Some((text.as_str(), end)), "{source:?}");
                from = end;
            }
        }
    }
    #[test]
    fn typed_math_preserves_the_earliest_match_across_probe_limits() {
        let at_boundary = format!("{}\\(🙂z\\) and $🙂z$", "é".repeat(96));
        assert_eq!(typed_math(&at_boundary, "🙂z", 0), Some(("\\(🙂z\\)", 201)));
        let dense = format!("{}$x$ then \\(x\\)", "bad$ \\ref ".repeat(12));
        let at = dense.find("$x$").unwrap();
        assert_eq!(typed_math(&dense, "x", 0), Some(("$x$", at + 3)));
        assert_eq!(typed_math(&dense, "x", at + 3), Some(("\\(x\\)", dense.len())));

        let straddling = format!("{}\\(x\\)", "a".repeat(191));
        assert_eq!(typed_math(&straddling, "x", 0), Some(("\\(x\\)", straddling.len())));
        assert_eq!(typed_math("é$x$", "x", 1), None);
    }
}
