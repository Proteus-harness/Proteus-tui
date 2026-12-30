//! Renders tool patches as split or unified diffs.

mod window;

use self::window::{Mounted, window};
use std::cell::RefCell;
use std::fmt::Write as _;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use opentui::prelude::*;
use opentui::syntax::SyntaxTheme;
use opentui::widget::{Diff, DiffColors, DiffGutter, DiffView};

use crate::theme::{Paints, Theme};

/// One hunk of a patch: its `@@` line, and the file headers followed by the hunk alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub header: Option<String>,
    pub patch: String,
}

/// Keep single-hunk patches intact.
pub fn split_hunks(patch: &str) -> Vec<Hunk> {
    split::<false>(patch).0
}

const HEADER_SEARCH_BYTES: usize = 1_024;

/// Candidate headers only occur at the beginning of the patch or after an LF.
fn visit_hunk_lines(patch: &str, mut visit: impl FnMut(usize, &str)) {
    if patch.len() < HEADER_SEARCH_BYTES {
        let mut offset = 0;
        for line in patch.split_inclusive('\n') {
            if line.starts_with("@@ -") {
                visit(offset, line);
            }
            offset += line.len();
        }
        return;
    }
    static HEADER: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(b"\n@@ -"));
    let starts = patch
        .starts_with("@@ -")
        .then_some(0)
        .into_iter()
        .chain(HEADER.find_iter(patch.as_bytes()).map(|offset| offset + 1));
    for start in starts {
        visit(start, patch[start..].split_inclusive('\n').next().unwrap_or_default());
    }
}

/// Gather hunk boundaries and the gutter extent without visiting ordinary lines.
fn split<const GUTTER: bool>(patch: &str) -> (Vec<Hunk>, i64) {
    let mut starts = Vec::new();
    let mut last = 1;
    visit_hunk_lines(patch, |offset, line| {
        if is_hunk_header(line) {
            starts.push(offset);
        }
        if GUTTER {
            // Legacy gutter ranges are intentionally looser than the split grammar.
            last = last.max(hunk_last_line(&line["@@ -".len()..]).unwrap_or(1));
        }
    });
    if starts.len() <= 1 {
        return (vec![Hunk { header: None, patch: patch.to_owned() }], last);
    }
    let prefix = &patch[..starts[0]];
    (
        starts
            .iter()
            .enumerate()
            .map(|(index, &start)| {
                let end = starts.get(index + 1).copied().unwrap_or(patch.len());
                let line_end = patch[start..end].find('\n').map_or(end, |at| start + at);
                Hunk {
                    header: Some(patch[start..line_end].to_owned()),
                    patch: format!("{prefix}{}", &patch[start..end]),
                }
            })
            .collect(),
        last,
    )
}

/// The hunks [`split_hunks`] finds in `patch`, counted without splitting it: at least one.
pub fn hunk_count(patch: &str) -> usize {
    if patch.len() < HEADER_SEARCH_BYTES {
        return patch.lines().filter(|line| is_hunk_header(line)).count().max(1);
    }
    let mut count = 0;
    visit_hunk_lines(patch, |_, line| count += usize::from(is_hunk_header(line)));
    count.max(1)
}

/// `@@ -a[,b] +c[,d] @@` followed by anything.
fn is_hunk_header(line: &str) -> bool {
    let range = |text: &str, sign: char| -> Option<usize> {
        let rest = text.strip_prefix(sign)?;
        let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
        let start = digits(rest);
        if start == 0 {
            return None;
        }
        let Some(count) = rest[start..].strip_prefix(',') else { return Some(1 + start) };
        let length = digits(count);
        (length > 0).then_some(1 + start + 1 + length)
    };
    let Some(rest) = line.strip_prefix("@@ ") else { return false };
    let Some(old) = range(rest, '-') else { return false };
    let Some(rest) = rest[old..].strip_prefix(' ') else { return false };
    range(rest, '+').is_some_and(|new| rest[new..].starts_with(" @@"))
}

/// The `diff.*` tokens as the Edit tool passes them to `<diff>`.
pub fn colors(theme: &Theme) -> DiffColors {
    let diff = &theme.diff;
    DiffColors {
        line_number: diff.line_number.text,
        line_number_bg: diff.background.context,
        added_bg: diff.background.added,
        removed_bg: diff.background.removed,
        context_bg: diff.background.context,
        added_content_bg: None,
        removed_content_bg: None,
        context_content_bg: None,
        added_sign: diff.highlight.added,
        removed_sign: diff.highlight.removed,
        added_line_number_bg: diff.line_number.background.added,
        removed_line_number_bg: diff.line_number.background.removed,
    }
}

/// The colors of a patch view: the diff's own, the code's text, and the `@@` rows of later hunks.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub colors: DiffColors,
    pub text: Color,
    pub hunk_header: Color,
    pub hunk_header_bg: Color,
}

impl Look {
    fn display(&self, diff: Diff, gutter: DiffGutter, patch: impl Into<String>) -> Diff {
        let diff = diff.colors(self.colors).gutter(gutter).set_diff(patch);
        let (left, right) = diff.code_views();
        for code in [left, right] {
            code.fg(self.text).focusable(false);
        }
        finish(&diff)
    }

    fn restyle(&self, diff: &Diff, syntax: &Arc<SyntaxTheme>) {
        diff.syntax_theme(syntax.clone()).colors(self.colors);
        let (left, right) = diff.code_views();
        for code in [left, right] {
            code.fg(self.text);
        }
    }
}

/// A patch with line numbers, highlighted as `filetype`: a column of one [`Diff`] per hunk, with the `@@` line of
/// each later hunk in a row of its own. The hunks share one gutter width, with `gutter_padding` extra cells before
/// the line numbers (`PatchDiff`'s `gutterPadding`).
#[allow(clippy::too_many_arguments)]
pub fn view(
    app: &App,
    theme: &Theme,
    syntax: &Arc<SyntaxTheme>,
    patch: &str,
    view: DiffView,
    filetype: Option<&str>,
    wrap: WrapMode,
    gutter_padding: u32,
) -> View {
    view_with(app, &look(theme), syntax, patch, view, filetype, wrap, gutter_padding)
}

/// [`view`], restyled in place by `paints`: the diffs keep their code and its highlight.
#[allow(clippy::too_many_arguments)]
pub fn view_painted(
    app: &App,
    theme: &Theme,
    syntax: &Arc<SyntaxTheme>,
    patch: &str,
    view: DiffView,
    filetype: Option<&str>,
    wrap: WrapMode,
    gutter_padding: u32,
    paints: &Paints,
) -> View {
    let patch = Patch::new(app, theme, syntax, patch, view, filetype, wrap, gutter_padding);
    let column = patch.view().clone();
    paints.keep(move |theme| patch.restyle(theme, &crate::code::syntax_theme(theme)));
    column
}

/// A [`view`] that changes in place: its theme, unified or split, and the patch it shows. Its column stays, so it
/// keeps its place in its parent, and a theme or a view keeps the diffs, their code and its highlight.
pub struct Patch {
    column: View,
    parts: RefCell<Vec<Part>>,
}

impl Patch {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        app: &App,
        theme: &Theme,
        syntax: &Arc<SyntaxTheme>,
        patch: &str,
        view: DiffView,
        filetype: Option<&str>,
        wrap: WrapMode,
        gutter_padding: u32,
    ) -> Self {
        let (column, parts) = build(app, &look(theme), syntax, patch, view, filetype, wrap, gutter_padding);
        Self { column, parts: RefCell::new(parts) }
    }

    /// The column the patch shows in.
    pub fn view(&self) -> &View {
        &self.column
    }

    /// Shows the hunks unified or split.
    pub fn set_view(&self, view: DiffView) {
        for part in self.parts.borrow().iter() {
            if let Part::Diff(diff) = part {
                finish(&diff.view(view));
            }
        }
    }

    /// Shows `patch` instead, as [`Patch::new`] would; the column stays and the hunks in it are built again.
    #[allow(clippy::too_many_arguments)]
    pub fn set_patch(
        &self,
        app: &App,
        theme: &Theme,
        syntax: &Arc<SyntaxTheme>,
        patch: &str,
        view: DiffView,
        filetype: Option<&str>,
        wrap: WrapMode,
        gutter_padding: u32,
    ) {
        self.column.clear();
        *self.parts.borrow_mut() =
            fill(&self.column, app, &look(theme), syntax, patch, view, filetype, wrap, gutter_padding);
    }

    /// The first row of each hunk: the first hunk's diff, then each later hunk's `@@` row.
    pub fn hunk_rows(&self) -> Vec<AnyWidget> {
        let parts = self.parts.borrow();
        parts
            .iter()
            .enumerate()
            .filter_map(|(index, part)| match part {
                Part::Diff(diff) if index == 0 => Some(diff.as_any()),
                Part::Header(row, _) => Some(row.as_any()),
                Part::Diff(_) => None,
            })
            .collect()
    }

    /// Paints the patch in `theme`, whose syntax theme is `syntax`.
    pub fn restyle(&self, theme: &Theme, syntax: &Arc<SyntaxTheme>) {
        let look = look(theme);
        for part in self.parts.borrow().iter() {
            match part {
                Part::Header(row, text) => {
                    row.bg(look.hunk_header_bg);
                    text.fg(look.hunk_header).bg(look.hunk_header_bg);
                }
                Part::Diff(diff) => look.restyle(diff, syntax),
            }
        }
    }
}

/// A widget of a patch view that takes the theme's colors.
enum Part {
    /// A later hunk's `@@` row and its text.
    Header(View, Text),
    Diff(Diff),
}

fn look(theme: &Theme) -> Look {
    Look {
        colors: colors(theme),
        text: theme.text.base,
        hunk_header: theme.diff.text.hunk_header,
        hunk_header_bg: theme.diff.background.context,
    }
}

/// Added files longer than this go in chunks (`VIRTUAL_MIN_LINES`).
const CHUNKED_MIN_LINES: usize = 3000;
/// The lines of one chunk (`VIRTUAL_CHUNK_LINES`).
const CHUNK_LINES: usize = 128;

/// One chunk of an added file: a patch of its own, `rows` lines tall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddedChunk {
    pub patch: String,
    pub rows: usize,
}

/// `splitAddedPatch`: a patch that only adds one whole file, in chunks of `size` lines, each with the file headers
/// and its own `@@` line. `None` for any other patch.
pub fn split_added(patch: &str, size: usize) -> Option<Vec<AddedChunk>> {
    let file = added_file(patch, 0, Some(size))?;
    let prefix_end = file.prefix_end;
    Some(
        file.ranges(size)
            .map(|range| AddedChunk { patch: range.render(patch, prefix_end), rows: range.rows })
            .collect(),
    )
}

/// Whether [`Chunked::new`] takes `patch`: it adds one whole file of more than 3,000 lines.
pub fn chunks(patch: &str) -> bool {
    added_file(patch, CHUNKED_MIN_LINES + 1, None).is_some()
}

fn chunked_file(patch: &str) -> Option<AddedFile> {
    added_file(patch, CHUNKED_MIN_LINES + 1, Some(CHUNK_LINES))
}

/// The lines of the file `patch` adds, when [`split_added`] takes it, counted without splitting it; `None` for any
/// other patch.
pub fn added_lines(patch: &str) -> Option<usize> {
    Some(added_file(patch, 0, None)?.lines)
}

struct AddedFile {
    prefix_end: usize,
    body: Range<usize>,
    lines: usize,
    cuts: Vec<usize>,
}

/// Validate the whole addition before allocating chunks or replacing a visible diff.
fn added_file(patch: &str, minimum_lines: usize, chunk_size: Option<usize>) -> Option<AddedFile> {
    let (start, tag) = patch.match_indices("@@ -0,0 +1,").find(|&(i, _)| i == 0 || patch.as_bytes()[i - 1] == b'\n')?;
    let (header, body) = patch[start + tag.len()..].split_once('\n')?;
    let lines = header.split_once(" @@")?.0.parse().ok()?;
    if lines < minimum_lines {
        // A short addition will use a regular diff regardless of its body.
        return None;
    }
    let body = body.strip_suffix('\n').unwrap_or(body);
    let body_start = start + tag.len() + header.len() + 1;
    let mut rows = body.split('\n');
    let mut cuts = Vec::new();
    if let Some(size) = chunk_size.filter(|&size| size != 0) {
        // Validate and record each chunk boundary in one visit to the body.
        // No widgets or patch copies are created until validation succeeds.
        let mut offset = body_start;
        let mut until_cut = size;
        for index in 0..lines {
            let row = rows.next()?;
            row.strip_prefix('+')?;
            offset += row.len();
            until_cut -= 1;
            if until_cut == 0 && index + 1 < lines {
                cuts.push(offset);
                until_cut = size;
            }
            offset += 1;
        }
    } else {
        for _ in 0..lines {
            rows.next()?.strip_prefix('+')?;
        }
    }
    if let Some(last) = rows.next()
        && (!last.starts_with("\\ No newline at end of file") || rows.next().is_some())
    {
        return None;
    }
    Some(AddedFile { prefix_end: start, body: body_start..body_start + body.len(), lines, cuts })
}

struct AddedRange {
    body: Range<usize>,
    first: usize,
    rows: usize,
}

impl AddedFile {
    fn ranges(self, size: usize) -> impl Iterator<Item = AddedRange> {
        let Self { body, lines, cuts, .. } = self;
        let mut cuts = cuts.into_iter();
        let mut start = body.start;
        (0..lines).step_by(size).map(move |first| {
            let rows = size.min(lines - first);
            // Keep an optional no-newline marker on the last chunk only.
            let end = if first + rows == lines {
                body.end
            } else {
                cuts.next().expect("validated chunk boundary")
            };
            let range = AddedRange { body: start..end, first: first + 1, rows };
            start = end + 1;
            range
        })
    }
}

impl AddedRange {
    fn render(&self, patch: &str, prefix_end: usize) -> String {
        let prefix = &patch[..prefix_end];
        let text = &patch[self.body.clone()];
        let Self { first, rows, .. } = self;
        // Like cloning a ready String, use one allocation when mounting a chunk.
        let header_len = "@@ -0,0 +, @@\n".len() + (first.ilog10() + rows.ilog10() + 2) as usize;
        let mut rendered = String::with_capacity(prefix.len() + header_len + text.len());
        rendered.push_str(prefix);
        writeln!(rendered, "@@ -0,0 +{first},{rows} @@").expect("writing to String cannot fail");
        rendered.push_str(text);
        rendered
    }
}

/// Never retain generated hunk text outside its mounted diff. Slots only point into the original patch.
struct ChunkContent {
    patch: Rc<str>,
    prefix_end: usize,
    slots: Vec<(View, AddedRange)>,
}

impl ChunkContent {
    fn attach(root: &View, app: &App, file: AddedFile, patch: Rc<str>) -> Self {
        let prefix_end = file.prefix_end;
        let slots = file
            .ranges(CHUNK_LINES)
            .map(|range| {
                let slot = View::new(app).height(range.rows as u32).shrink(0.0);
                root.add(&slot);
                (slot, range)
            })
            .collect();
        Self { patch, prefix_end, slots }
    }
}

/// Virtualizes added files over 3,000 lines in unwrapped 128-row chunks. Unmounted chunks reserve their full height;
/// mounted chunks highlight independently.
pub struct Chunked {
    root: View,
    app: App,
    filetype: Option<String>,
    gutter_padding: u32,
    content: RefCell<ChunkContent>,
    mounted: RefCell<Mounted<Diff>>,
    gutter: std::cell::Cell<DiffGutter>,
    look: std::cell::Cell<Look>,
    syntax: RefCell<Arc<SyntaxTheme>>,
}

impl Chunked {
    /// The chunks of `patch` when it adds one file of more than 3,000 lines, drawn as [`view`] draws a patch.
    pub fn new(
        app: &App,
        theme: &Theme,
        syntax: &Arc<SyntaxTheme>,
        patch: &str,
        filetype: Option<&str>,
        gutter_padding: u32,
    ) -> Option<Self> {
        let file = chunked_file(patch)?;
        Some(Self::from_file(app, theme, syntax, file, Rc::from(patch), filetype, gutter_padding))
    }

    /// Like [`Self::new`], sharing the caller's existing patch allocation.
    pub fn new_from_rc(
        app: &App,
        theme: &Theme,
        syntax: &Arc<SyntaxTheme>,
        patch: &Rc<str>,
        filetype: Option<&str>,
        gutter_padding: u32,
    ) -> Option<Self> {
        let file = chunked_file(patch)?;
        Some(Self::from_file(app, theme, syntax, file, patch.clone(), filetype, gutter_padding))
    }

    fn from_file(
        app: &App,
        theme: &Theme,
        syntax: &Arc<SyntaxTheme>,
        file: AddedFile,
        patch: Rc<str>,
        filetype: Option<&str>,
        gutter_padding: u32,
    ) -> Self {
        crate::grammars::register();
        let root = View::new(app).width(Length::Percent(100.0));
        let gutter = chunk_gutter(gutter_padding, file.lines);
        let content = ChunkContent::attach(&root, app, file, patch);
        let chunked = Self {
            root,
            app: app.clone(),
            filetype: filetype.map(str::to_owned),
            gutter_padding,
            content: RefCell::new(content),
            mounted: RefCell::default(),
            gutter: std::cell::Cell::new(gutter),
            look: std::cell::Cell::new(look(theme)),
            syntax: RefCell::new(syntax.clone()),
        };
        // Until the first `show`, the first chunks, as TS's first frame has them.
        chunked.show(0, 0);
        chunked
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    /// Shows `patch` instead, in the same root, when it adds one file of more than 3,000 lines; `false`, changing
    /// nothing, for any other patch.
    pub fn set_patch(&self, patch: &str) -> bool {
        let Some(file) = chunked_file(patch) else { return false };
        self.replace(file, Rc::from(patch));
        true
    }

    /// Like [`Self::set_patch`], sharing the caller's existing patch allocation.
    pub fn set_patch_from_rc(&self, patch: &Rc<str>) -> bool {
        let Some(file) = chunked_file(patch) else { return false };
        self.replace(file, patch.clone());
        true
    }

    fn replace(&self, file: AddedFile, patch: Rc<str>) {
        crate::grammars::register();
        self.gutter.set(chunk_gutter(self.gutter_padding, file.lines));
        self.root.clear();
        *self.mounted.borrow_mut() = Mounted::default();
        *self.content.borrow_mut() = ChunkContent::attach(&self.root, &self.app, file, patch);
        self.show(0, 0);
    }

    /// Paints the mounted chunks in `theme`, whose syntax theme is `syntax`, and the ones mounted from now on.
    pub fn restyle(&self, theme: &Theme, syntax: &Arc<SyntaxTheme>) {
        let look = look(theme);
        self.look.set(look);
        *self.syntax.borrow_mut() = syntax.clone();
        for diff in self.mounted.borrow().items() {
            look.restyle(diff, syntax);
        }
    }

    fn make(&self, patch: String) -> Diff {
        let look = self.look.get();
        let diff = Diff::new(&self.app)
            .view(DiffView::Unified)
            .filetype(self.filetype.as_deref())
            .syntax_theme(self.syntax.borrow().clone())
            .wrap(WrapMode::None);
        look.display(diff, self.gutter.get(), patch)
    }

    /// Mounts the chunks that rows `top..top + height` of the file overlap, and one on each side, and unmounts the
    /// others; whether it mounted or unmounted any.
    pub fn show(&self, top: i64, height: i64) -> bool {
        let content = self.content.borrow();
        self.mounted.borrow_mut().show(
            window(top, height, CHUNK_LINES as i64, content.slots.len()),
            |i| {
                let (slot, range) = &content.slots[i];
                let made = self.make(range.render(&content.patch, content.prefix_end));
                slot.add(&made);
                made
            },
            |i| {
                content.slots[i].0.clear();
            },
        )
    }

    /// The patch lines of the mounted chunks.
    pub fn mounted_lines(&self) -> usize {
        let mounted = self.mounted.borrow();
        mounted.items().map(|diff| diff.diff().lines().count()).sum()
    }
}

fn chunk_gutter(padding: u32, lines: usize) -> DiffGutter {
    DiffGutter { padding_left: 1 + padding, min_digits: Some(lines.to_string().len() as u32) }
}

/// [`view`] in the colors of `look`, for clients with their own theme roles (mini).
#[allow(clippy::too_many_arguments)]
pub fn view_with(
    app: &App,
    look: &Look,
    syntax: &Arc<SyntaxTheme>,
    patch: &str,
    view: DiffView,
    filetype: Option<&str>,
    wrap: WrapMode,
    gutter_padding: u32,
) -> View {
    build(app, look, syntax, patch, view, filetype, wrap, gutter_padding).0
}

#[allow(clippy::too_many_arguments)]
fn build(
    app: &App,
    look: &Look,
    syntax: &Arc<SyntaxTheme>,
    patch: &str,
    view: DiffView,
    filetype: Option<&str>,
    wrap: WrapMode,
    gutter_padding: u32,
) -> (View, Vec<Part>) {
    let column = View::new(app).width(Length::Percent(100.0));
    let parts = fill(&column, app, look, syntax, patch, view, filetype, wrap, gutter_padding);
    (column, parts)
}

/// Adds the hunks of `patch` to `column`, as [`build`] does.
#[allow(clippy::too_many_arguments)]
fn fill(
    column: &View,
    app: &App,
    look: &Look,
    syntax: &Arc<SyntaxTheme>,
    patch: &str,
    view: DiffView,
    filetype: Option<&str>,
    wrap: WrapMode,
    gutter_padding: u32,
) -> Vec<Part> {
    crate::grammars::register();
    let mut parts = Vec::new();
    let (hunks, last) = split::<true>(patch);
    let gutter = DiffGutter { padding_left: 1 + gutter_padding, min_digits: Some(last.to_string().len() as u32) };
    for (index, hunk) in hunks.into_iter().enumerate() {
        if index > 0 {
            let header = format!(" {}", hunk.header.unwrap_or_default());
            let header = Text::new(app, header).fg(look.hunk_header).bg(look.hunk_header_bg);
            let row = View::new(app).width(Length::Percent(100.0)).height(1).bg(look.hunk_header_bg).child(&header);
            column.add(&row);
            parts.push(Part::Header(row, header));
        }
        let diff = Diff::new(app).view(view).filetype(filetype).syntax_theme(syntax.clone()).wrap(wrap);
        let diff = look.display(diff, gutter, hunk.patch);
        column.add(&diff);
        parts.push(Part::Diff(diff));
    }
    parts
}

/// Lets the diff's code views drop their parse trees, about 40 bytes per byte of code, once their highlight lands:
/// a patch never grows, and a theme restyles the highlight without one. Text that changes, as switching between
/// unified and split changes it, keeps a tree again until the next call.
fn finish(diff: &Diff) -> Diff {
    let (left, right) = diff.code_views();
    left.finish();
    right.finish();
    diff.clone()
}

/// The largest line number this header reaches on either side.
fn hunk_last_line(ranges: &str) -> Option<i64> {
    let end = |range: &str| {
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        Some(start.parse::<i64>().ok()? + count.parse::<i64>().ok()? - 1)
    };
    let (old, rest) = ranges.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    Some(end(old)?.max(end(new)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentui::testing::TestApp;

    // A patch from a tool is untrusted text: a line that only looks like a hunk header starts no hunk.
    #[test]
    fn malformed_hunk_headers_start_no_hunk() {
        for line in ["@@ -1, +1 @@", "@@ -a +1 @@", "@@ -1 +1@@", " @@ -1 +1 @@"] {
            assert!(!is_hunk_header(line), "{line}");
        }
    }

    #[test]
    fn hunks_use_line_boundaries_but_keep_legacy_gutter_ranges() {
        let prefix = "--- a/é\r\n+++ b/é\r\n";
        let first = "@@ -1 +1 @@ first\r\n+quoted @@ -8 +9 @@\r\n";
        let loose = "@@ -2,+5 +3,+21 @@ only for the gutter\r\n";
        let second = "@@ -7 +12,2 @@ end\r\n+末\r\n+🧲";
        let patch = format!("{prefix}{first}{loose}{second}");
        assert_eq!(split::<true>(&patch).1, 23);
        assert_eq!(
            split_hunks(&patch),
            vec![
                Hunk { header: Some("@@ -1 +1 @@ first\r".into()), patch: format!("{prefix}{first}{loose}") },
                Hunk { header: Some("@@ -7 +12,2 @@ end\r".into()), patch: format!("{prefix}{second}") },
            ]
        );
        assert_eq!(split::<true>("@@ -7 +12,2 @@").1, 13);
        assert_eq!(split::<true>("@@ -9\n +900 @@").1, 1);
        assert_eq!(split_hunks("@@ -99 +0 @@\n+@@ -44 +3 @@").len(), 1);
    }

    #[test]
    fn hunk_probe_only_accepts_literal_header_starts() {
        let prefix = "file header\r\n";
        let first = "@@ -1 +3 @@\r\n";
        let second = "@@ -18 +20,2 @@ final";
        let body = "+decorator @@ -987 +321 @@\r\n @@ -8 +42 @@\n".repeat(180);
        let patch = format!("{prefix}{first}{body}{second}");
        assert_eq!(hunk_count(&patch), 2);
        assert_eq!(split::<true>(&patch).1, 21);
        let split = split_hunks(&patch);
        assert_eq!(split[0].patch, format!("{prefix}{first}{body}"));
        assert_eq!(split[1].patch, format!("{prefix}{second}"));
        assert_eq!(split_hunks(first)[0].patch, first);
    }

    #[test]
    fn chunked_admission_keeps_the_line_threshold_and_validates_large_bodies() {
        let small = format!("@@ -0,0 +1,3000 @@\n{}", "+界\n".repeat(3000));
        let large = format!("@@ -0,0 +1,3001 @@\n{}", "+界\r\n".repeat(3001));
        assert!(!chunks(&small));
        assert_eq!(added_lines(&small), Some(3000));
        assert!(chunks(&large));
        assert_eq!(added_lines(&large), Some(3001));

        let truncated = format!("@@ -0,0 +1,3001 @@\n{}", "+界\n".repeat(3000));
        assert!(!chunks(&truncated));
        assert!(added_lines(&truncated).is_none());
        assert!(split_added(&truncated, 128).is_none());
    }

    #[test]
    fn chunk_boundaries_are_recorded_only_for_planned_valid_additions() {
        let rows = 3001;
        let patch = format!("@@ -0,0 +1,{rows} @@\n{}", "+界🧭\r\n".repeat(rows));
        assert!(added_file(&patch, 0, None).unwrap().cuts.is_empty());
        for size in [1, 2, 127, 128, 129, rows + 1] {
            let file = added_file(&patch, 0, Some(size)).unwrap();
            assert_eq!(file.cuts.len(), (rows - 1) / size);
            let source = &patch[file.body.clone()];
            let expected: Vec<_> = source.split('\n').collect();
            for range in file.ranges(size) {
                let first = range.first - 1;
                assert_eq!(&patch[range.body], expected[first..first + range.rows].join("\n"));
            }
        }
        let truncated = format!("@@ -0,0 +1,{rows} @@\n{}", "+界\n".repeat(rows - 1));
        assert!(added_file(&truncated, 0, Some(128)).is_none());
    }

    #[test]
    fn indexed_addition_keeps_unicode_and_the_final_no_newline_marker() {
        let prefix = "diff --git a/é b/é\r\n--- /dev/null\r\n+++ b/é\r\n";
        let no_newline = "\\ No newline at end of file";
        for tail in ["", "\n"] {
            let patch = format!("{prefix}@@ -0,0 +1,3 @@\r\n+я\r\n+😀\r\n+é\r\n{no_newline}{tail}");
            assert_eq!(
                split_added(&patch, 2).unwrap(),
                vec![
                    AddedChunk { patch: format!("{prefix}@@ -0,0 +1,2 @@\n+я\r\n+😀\r"), rows: 2 },
                    AddedChunk { patch: format!("{prefix}@@ -0,0 +3,1 @@\n+é\r\n{no_newline}"), rows: 1 },
                ]
            );
            assert!(split_added(&format!("{patch}\n+unexpected"), 2).is_none());
        }
    }

    #[test]
    fn chunked_widget_shares_source_instead_of_retaining_offscreen_patch_copies() {
        let app = TestApp::new(80, 24);
        let theme = crate::theme::Catalog::default().load("opencode", crate::theme::ThemeMode::Dark).unwrap().theme;
        let syntax = crate::code::syntax_theme(&theme);
        let mut source = String::from("--- /dev/null\n+++ b/large\n@@ -0,0 +1,8192 @@\n");
        let offscreen_row = "x".repeat(1152);
        for i in 0..8192 {
            source.push('+');
            source.push_str(if i < CHUNK_LINES * 2 { "visible" } else { &offscreen_row });
            source.push('\n');
        }
        let source = Rc::<str>::from(source);
        let widget = Chunked::new_from_rc(app.app(), &theme, &syntax, &source, None, 0).unwrap();
        let content = widget.content.borrow();
        assert!(Rc::ptr_eq(&content.patch, &source));
        assert_eq!(content.slots.len(), 64);

        // Before: one owned patch String per slot, even if never shown. After: one range per slot. This counts
        // retained chunk storage beyond the caller's original source, not mounted widgets or process RSS.
        let eager = split_added(&source, CHUNK_LINES).unwrap();
        let eager_bytes = eager.iter().map(|chunk| chunk.patch.len()).sum::<usize>()
            + eager.len() * std::mem::size_of::<(View, String)>();
        let indexed_bytes =
            std::mem::size_of::<ChunkContent>() + content.slots.capacity() * std::mem::size_of::<(View, AddedRange)>();
        assert!(eager_bytes - indexed_bytes > 8 * 1024 * 1024, "{eager_bytes} -> {indexed_bytes} bytes");
        eprintln!("retained chunk storage (eager lower bound): {eager_bytes} -> {indexed_bytes} bytes");
    }
}
