//! Proteus sends apply_patch text as an argument and git_diff as plain output.
//! Use only data recorded with the call. The checkout may have changed since.
use std::borrow::Cow;
use std::fmt::Write;
use std::ops::Range;

use opencode_api::generated::SessionMessageAssistantToolState;

use super::{
    Context, DiffView, File, Props, Shown, Status, applied, files_fingerprint, fingerprint, format_path, parse_files,
    targets,
};
use crate::dialogs::open::truncate_file_path;
use crate::features::terminal_text::strip_ansi;
use crate::prelude::*;
use crate::routes::session::tools::output::one_line;

pub(super) fn input<'a>(props: &Props<'a>) -> Option<&'a str> {
    if let SessionMessageAssistantToolState::Streaming(state) = &props.part.state {
        // A streaming input can be an unfinished JSON object. Only raw
        // patch text already has meaningful file headers at this point.
        return state.input.trim_start().starts_with("*** ").then_some(&state.input);
    }
    ["patch", "input", "patchText", "value"]
        .into_iter()
        .find_map(|key| props.input.get(key).str().filter(|s| !s.trim().is_empty()))
}

pub(super) fn header(line: &str) -> Option<(&'static str, &str)> {
    [("*** Add File: ", "+"), ("*** Delete File: ", "−"), ("*** Update File: ", "")].into_iter().find_map(
        |(prefix, kind)| {
            let path = line.strip_prefix(prefix)?.trim();
            (!path.is_empty()).then_some((kind, path))
        },
    )
}

#[derive(Debug, Default)]
pub(super) struct Change {
    path: String,
    operation: &'static str,
    text: String,
    added: usize,
    removed: usize,
    relative: bool,
    has_diff: bool,
}

impl Change {
    fn line(&mut self, line: &str, open: bool) {
        if line.starts_with('+') {
            self.added += 1
        }
        if line.starts_with('-') {
            self.removed += 1
        }
        self.has_diff |= line.starts_with(['+', '-', ' ']);
        if open {
            self.text.push_str(line);
            self.text.push('\n');
        }
    }
}

fn parse_patch(raw: &str, open: bool) -> Vec<Change> {
    let mut files: Vec<Change> = vec![];
    let mut lines = raw.lines();
    // The iterator at the last file header's end borrows its body from the
    // original patch. Synthesizing local hunk headers needs no staging String.
    let mut body = lines.clone();
    let mut count = 0;
    let mut unified = None;
    while let Some(line) = lines.next() {
        if line == "*** End Patch" {
            break;
        }
        if let Some((op, path)) = header(line) {
            if open {
                if unified == Some(false)
                    && let Some(file) = files.last_mut()
                {
                    render_patch_body(file, body.take(count), raw.len());
                }
                body = lines.clone();
                count = 0;
                unified = None;
            }
            files.push(Change { path: path.to_owned(), operation: op, ..Change::default() });
        } else if let Some(file) = files.last_mut() {
            count += usize::from(open && unified != Some(true));
            if let Some(to) = line.strip_prefix("*** Move to: ") {
                file.path.push_str(" → ");
                file.path.push_str(to.trim());
            } else if !matches!(line, "*** End of File" | "*** Begin Patch") {
                // Absolute hunks already have display headers. Keep the existing one-pass construction.
                let copy = open && *unified.get_or_insert_with(|| line.starts_with("@@ -"));
                file.line(line, copy);
            }
        }
    }
    if unified == Some(false)
        && let Some(file) = files.last_mut()
    {
        render_patch_body(file, body.take(count), raw.len());
    }
    files
}

fn render_patch_body<'a>(file: &mut Change, lines: impl Iterator<Item = &'a str>, patch_bytes: usize) {
    if patch_bytes >= 512 * 1024 {
        render_relative_body::<true>(file, lines);
    } else {
        render_relative_body::<false>(file, lines);
    }
}

fn render_relative_body<'a, const WIDE: bool>(file: &mut Change, lines: impl Iterator<Item = &'a str>) {
    // Codex patch hunks have no absolute positions. Preserve the old local
    // headers, including normalizing the CR of a line's second pass.
    file.relative = file.operation != "+";
    let mut lines = lines
        .filter(|line| !matches!(*line, "*** End of File" | "*** Begin Patch") && !line.starts_with("*** Move to: "))
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .peekable();
    let mut hunk_header = String::new();
    while lines.peek().is_some() {
        let mut label = "";
        while let Some(l) = lines.next_if(|s| s.starts_with("@@")) {
            if l.len() > 2 {
                label = &l[2..];
            }
        }
        let start = file.text.len();
        let (mut old, mut new) = (0, 0);
        // A minified replacement can put most of the patch in two lines.
        // Count at most those lines before writing the header and body.
        if WIDE && let Some(first) = lines.next_if(|line| line.len() >= 64 * 1024 && !line.starts_with("@@")) {
            let second = lines.next_if(|line| !line.starts_with("@@"));
            let prefetched = std::iter::once(first).chain(second);
            for line in prefetched.clone() {
                old += usize::from(!line.starts_with('+'));
                new += usize::from(!line.starts_with('-'));
            }
            if lines.peek().is_none_or(|line| line.starts_with("@@")) {
                hunk_header.clear();
                write_local_header(&mut hunk_header, label, old, new);
                let body_bytes = prefetched
                    .clone()
                    .map(|line| line.len() + 1 + usize::from(!line.starts_with(['+', '-', ' '])))
                    .sum::<usize>();
                file.text.reserve(hunk_header.len() + body_bytes);
                file.text.push_str(&hunk_header);
                for line in prefetched {
                    write_local_line(&mut file.text, line);
                }
                continue;
            }
            for line in prefetched {
                write_local_line(&mut file.text, line);
            }
        }
        while let Some(l) = lines.next_if(|s| !s.starts_with("@@")) {
            old += usize::from(!l.starts_with('+'));
            new += usize::from(!l.starts_with('-'));
            write_local_line(&mut file.text, l);
        }
        if file.text.len() != start {
            hunk_header.clear();
            write_local_header(&mut hunk_header, label, old, new);
            file.text.insert_str(start, &hunk_header);
        }
    }
}

#[inline]
fn write_local_header(out: &mut String, label: &str, old: usize, new: usize) {
    let _ = writeln!(out, "@@ -{},{old} +{},{new} @@{label}", usize::from(old > 0), usize::from(new > 0));
}

#[inline]
fn write_local_line(out: &mut String, line: &str) {
    if !line.starts_with(['+', '-', ' ']) {
        out.push(' ');
    }
    out.push_str(line);
    out.push('\n');
}

fn parse_git(raw: &str, open: bool) -> Vec<Change> {
    let mut files: Vec<Change> = Vec::new();
    let mut hunk = false;
    for line in raw.lines() {
        if let Some(names) = line.strip_prefix("diff --git ") {
            let path = names.split_once(" b/").map_or(names, |(_, to)| to);
            files.push(Change { path: path.to_string(), ..Change::default() });
            hunk = false;
            continue;
        }
        let Some(f) = files.last_mut() else { continue };
        if line.starts_with("@@ -") {
            hunk = true;
        }
        if hunk {
            f.line(line, open);
        } else if let Some(path) = line.strip_prefix("+++ b/") {
            f.path = path.trim_end_matches('\t').to_string();
        } else if line.starts_with("new file mode") {
            f.operation = "+";
        } else if line.starts_with("deleted file mode") {
            f.operation = "−";
        } else if let Some(old) = line.strip_prefix("rename from ") {
            f.path = old.to_owned();
        } else if let Some(new) = line.strip_prefix("rename to ") {
            f.path.push_str(" → ");
            f.path.push_str(new);
        }
    }
    files
}

fn parse_git_preview(raw: &str, open: bool) -> (Vec<Change>, Vec<Option<Range<usize>>>) {
    if open && raw.len() >= 64 * 1024 && raw.ends_with('\n') && memchr::memchr(b'\r', raw.as_bytes()).is_none() {
        // Reuse the original count-only parser; only wide open diffs need the
        // offsets, found by searching the two line-start markers without another line walk.
        let files = parse_git(raw, false);
        let ranges = git_hunk_ranges(raw, files.len());
        (files, ranges)
    } else {
        (parse_git(raw, open), Vec::new())
    }
}

/// A file's hunk body starts at its first hunk header and extends to the next file or EOF.
/// Only called for LF-terminated text without CR, so the old lines()+LF copy is identical.
#[cold]
fn git_hunk_ranges(raw: &str, files: usize) -> Vec<Option<Range<usize>>> {
    use memchr::memmem;
    let mut starts = raw
        .starts_with("diff --git ")
        .then_some(0)
        .into_iter()
        .chain(memmem::find_iter(raw.as_bytes(), b"\ndiff --git ").map(|at| at + 1))
        .peekable();
    let mut ranges = Vec::with_capacity(files);
    while let Some(start) = starts.next() {
        let end = starts.peek().copied().unwrap_or(raw.len());
        ranges.push(memmem::find(&raw.as_bytes()[start..end], b"\n@@ -").map(|at| start + at + 1..end));
    }
    debug_assert_eq!(ranges.len(), files);
    ranges
}

/// A stat-only call has no hunks. The histogram scales to the terminal
/// width, so only the summary's explicit (+) / (-) values are exact.
#[derive(Debug, PartialEq)]
struct Stat<'a> {
    files: usize,
    path: Option<&'a str>,
    counts: (usize, usize),
}

fn git_stat(text: &str) -> Option<Stat<'_>> {
    let number =
        |field: &str| field.split(|ch: char| !ch.is_ascii_digit()).find(|part| !part.is_empty())?.parse::<usize>().ok();
    let mut lines = text.trim_end().lines().rev();
    let (files, summary) = lines.next()?.split_once(',')?;
    let files = number(files)?;
    let (last, _) = lines.next()?.rsplit_once('|')?;
    let path = (files == 1).then(|| last.trim());
    let mut counts = (0, 0);
    for field in summary.split(',') {
        let field = field.trim_end();
        if field.ends_with("(+)") {
            counts.0 = number(field)?;
        } else if field.ends_with("(-)") {
            counts.1 = number(field)?;
        } else {
            return None;
        }
    }
    (files > 0).then_some(Stat { files, path, counts })
}

/// Borrow the call while rendering. Fingerprinting it before parsing keeps a
/// streaming sibling from rebuilding unchanged diffs on every text delta.
pub(super) struct Source<'a> {
    git: bool,
    raw: Cow<'a, str>,
    files: Vec<File<'a>>,
    applied: Vec<(&'a str, &'a str)>,
    path: Option<&'a str>,
}

pub(super) struct Preview {
    pub title: String,
    pub counts: (usize, usize),
    pub clickable: bool,
    pub files: Vec<Change>,
    pub raw_ranges: Vec<Option<Range<usize>>>,
}

impl<'a> Source<'a> {
    pub(super) fn read(props: &'a Props<'_>) -> Self {
        let git = props.part.name == "git_diff";
        let files = parse_files(props.metadata.get("files"));
        let raw = if git { props.output() } else { input(props).map(Cow::Borrowed).or_else(|| props.output()) }
            .unwrap_or_default();
        Self {
            git,
            raw,
            files,
            applied: applied(props.metadata.get("applied")),
            path: props.input.path().str().filter(|path| !path.is_empty()),
        }
    }

    pub(super) fn fingerprint(&self, props: &Props<'_>) -> u64 {
        fingerprint(&(
            self.git,
            &self.raw,
            self.path,
            props.input.get("stat").truthy(),
            files_fingerprint(&self.files),
            &self.applied,
            props.error(),
        ))
    }

    pub(super) fn fallback(&self) -> &str {
        if self.git && self.raw.trim() == "(no diff)" { "" } else { &self.raw }
    }

    pub(super) fn preview(&self, cx: &Context<'_>, props: &Props<'_>, open: bool) -> Preview {
        let (mut files, raw_ranges) = if !self.files.is_empty() {
            (
                self.files
                    .iter()
                    .map(|file| {
                        let has_diff = file.patch.lines().any(|line| line.starts_with("@@ -"));
                        Change {
                            operation: operation(file.kind),
                            path: file.relative_path.to_owned(),
                            added: file.additions.unwrap_or_default() as usize,
                            removed: file.deletions.unwrap_or_default() as usize,
                            has_diff,
                            text: if open && has_diff { file.patch.to_owned() } else { String::new() },
                            ..Default::default()
                        }
                    })
                    .collect(),
                Vec::new(),
            )
        } else if self.git {
            parse_git_preview(&self.raw, open)
        } else {
            (parse_patch(&self.raw, open), Vec::new())
        };
        if files.is_empty() {
            files.extend(self.applied.iter().map(|&(kind, path)| Change {
                operation: operation(kind),
                path: path.to_owned(),
                ..Default::default()
            }));
        }
        if files.is_empty() && !self.git {
            files.extend(targets(&self.raw).into_iter().map(|path| Change { path, ..Default::default() }));
        }

        let stat =
            if self.git && files.is_empty() && props.input.get("stat").truthy() { git_stat(&self.raw) } else { None };
        let count = stat.as_ref().map_or(files.len(), |entry| entry.files);
        let counts = match &stat {
            Some(entry) => entry.counts,
            None => files.iter().fold((0usize, 0usize), |(added, removed), file| {
                (added.saturating_add(file.added), removed.saturating_add(file.removed))
            }),
        };
        let mut title = if self.git { "git_diff" } else { "apply_patch" }.to_owned();
        let count_width = |value: usize| if value == 0 { 0 } else { value.to_string().len() + 2 };
        let width = cx.content_width().saturating_sub(6 + count_width(counts.0) + count_width(counts.1));
        let path = match files.as_slice() {
            [] if stat.is_some() => stat.and_then(|entry| entry.path),
            [] => self.path,
            [file] => Some(file.path.as_str()),
            _ => None,
        };
        if let Some(path) = path {
            let path = format_path(cx, Some(&strip_ansi(path)));
            let budget = width.saturating_sub(title.len() + 1);
            if budget > 0 {
                title.push(' ');
                title.push_str(&truncate_file_path(&path, budget as i64));
            }
        } else if count > 1 {
            let _ = write!(title, " · Файлов: {count}");
        }
        if self.git && props.status() == Status::Completed && files.is_empty() && self.fallback().trim().is_empty() {
            title.push_str(" · Изменений нет");
        }
        let clickable = props.status() == Status::Error
            || match files.as_slice() {
                [] => !self.fallback().trim().is_empty(),
                [file] => file.has_diff || self.has_copy_source(),
                _ => true,
            };
        Preview { title: one_line(&title, width), counts, clickable, files, raw_ranges }
    }

    /// An input with only a preamble is not a patch. Some older calls
    /// contain just that preamble and supply the real data in metadata.
    fn has_copy_source(&self) -> bool {
        if self.git {
            return self.raw.contains("diff --git ");
        }
        if self.files.iter().any(|file| file.patch.contains("@@ -")) {
            return false;
        }
        self.raw.lines().any(|line| header(line).is_some())
    }

    fn into_copy(self) -> String {
        if self.has_copy_source() {
            return self.raw.into_owned();
        }
        let patches = self.files.iter().map(|file| file.patch).filter(|patch| !patch.is_empty());
        let bytes = patches.clone().map(|patch| patch.len() + 1).sum::<usize>().saturating_sub(1);
        let mut copy = String::with_capacity(bytes);
        for (index, patch) in patches.enumerate() {
            if index != 0 {
                copy.push('\n');
            }
            copy.push_str(patch);
        }
        copy
    }

    pub(super) fn render(
        self,
        cx: &Context<'_>,
        shown: &Shown,
        files: Vec<Change>,
        raw_ranges: Vec<Option<Range<usize>>>,
        error: Option<&str>,
        body: &View,
        paints: &Paints,
    ) {
        if let Some(error) = error {
            let text = Text::new(cx.app, error.to_owned()).wrap(WrapMode::Word);
            body.add(&text);
            paints.add(cx.theme, move |theme| {
                text.fg(theme.text.feedback.error.base);
            });
        }
        // A range is produced only from raw Git output with a file header;
        // into_copy therefore returns that same raw snapshot.
        let shares_patch = raw_ranges.iter().any(Option::is_some);
        let mut ranges = raw_ranges.into_iter();
        let copy = self.into_copy();
        let copy = if shares_patch { CopyText::Shared(Rc::new(copy)) } else { CopyText::Owned(copy) };
        let single = files.len() == 1;
        for (index, file) in files.into_iter().enumerate() {
            let range = ranges.next().flatten();
            if single {
                add_diff(
                    cx.app,
                    cx.theme,
                    body,
                    &file,
                    patch_body(&file, range.as_ref(), copy.as_str()),
                    shown.wrap,
                    paints,
                );
            } else {
                let raw = range.as_ref().and_then(|_| copy.shared());
                add_file(cx, body, shown, index, file, raw, range, paints);
            }
        }
        if !copy.as_str().is_empty() {
            let button =
                Text::new(cx.app, "Копировать").shrink(0.0).mouse_pointer(MousePointer::POINTER).selectable(false);
            let weak = cx.tui.weak();
            button.on_click(move |event, _| {
                event.stop_propagation();
                if let Some(tui) = weak.upgrade() {
                    crate::features::selection::copy(&tui, copy.as_str(), "Дифф скопирован");
                }
            });
            body.add(&View::new(cx.app).row().justify(Justify::End).child(&button));
            paints.add(cx.theme, move |theme| {
                button.fg(theme.text.muted);
            });
        }
    }
}

fn patch_body<'a>(file: &'a Change, range: Option<&Range<usize>>, raw: &'a str) -> &'a str {
    range.map_or(file.text.as_str(), |range| &raw[range.clone()])
}

enum CopyText {
    Owned(String),
    Shared(Rc<String>),
}

impl CopyText {
    fn as_str(&self) -> &str {
        match self {
            Self::Owned(copy) => copy,
            Self::Shared(copy) => copy.as_str(),
        }
    }

    fn shared(&self) -> Option<Rc<String>> {
        match self {
            Self::Owned(_) => None,
            Self::Shared(copy) => Some(copy.clone()),
        }
    }
}

fn operation(kind: &str) -> &'static str {
    match kind {
        "add" => "+",
        "delete" => "−",
        _ => "",
    }
}

fn add_diff(app: &App, theme: &Theme, body: &View, file: &Change, text: &str, wrap: WrapMode, paints: &Paints) {
    if text.is_empty() {
        return;
    }
    if file.relative {
        let hint = Text::new(app, "Номера строк внутри фрагмента").selectable(false);
        body.add(&hint);
        paints.add(theme, move |theme| {
            hint.fg(theme.text.muted);
        });
    }
    body.add(&opencode_ui::diff::view_painted(
        app,
        theme,
        &opencode_ui::code::syntax_theme(theme),
        text,
        DiffView::Unified,
        opentui::syntax::filetype_for_path(&file.path),
        wrap,
        0,
        paints,
    ));
}

fn add_file(
    cx: &Context<'_>,
    parent: &View,
    shown: &Shown,
    index: usize,
    file: Change,
    raw: Option<Rc<String>>,
    range: Option<Range<usize>>,
    paints: &Paints,
) {
    let toggle = cx.toggles.switch();
    toggle.key(format!("{} {index} {}", shown.id, file.path));
    let arrow = Text::new(cx.app, "").width(1).selectable(false);
    let path = format_path(cx, Some(&strip_ansi(&file.path)));
    let label = if file.operation.is_empty() { path } else { format!("{} {path}", file.operation) };
    let name = Text::new(cx.app, label).min_width(0).grow(1.).wrap(WrapMode::None).selectable(false).truncate(true);
    let count =
        |n: usize, prefix: &str| Text::new(cx.app, format!("{prefix}{n}")).selectable(false).shrink(0.).visible(n > 0);
    let added = count(file.added, "+");
    let removed = count(file.removed, "−");
    let row = View::new(cx.app).row().gap(1).height(1).child(&arrow).child(&name).child(&added).child(&removed);
    parent.add(&row);
    let colored_arrow = arrow.clone();
    let colors = Paints::default();
    let child_colors = colors.clone();
    paints.add(cx.theme, move |theme| {
        name.fg(theme.text.base);
        colored_arrow.fg(theme.text.muted);
        added.fg(theme.diff.text.added);
        removed.fg(theme.diff.text.removed);
        child_colors.restyle(theme);
    });
    if patch_body(&file, range.as_ref(), raw.as_ref().map_or("", |raw| raw.as_str())).is_empty() {
        return;
    }
    let body = View::new(cx.app).column().shrink(0.);
    parent.add(&body);
    let app = cx.app.clone();
    let theme = cx.tui.live_theme();
    let wrap = shown.wrap;
    // Closing one file releases its diff and retains every sibling's state.
    let show = move |open: bool| {
        colors.clear();
        body.clear();
        body.visible(open);
        arrow.set_text(opencode_ui::disclosure(open));
        if open {
            add_diff(
                &app,
                &theme.get(),
                &body,
                &file,
                patch_body(&file, range.as_ref(), raw.as_ref().map_or("", |raw| raw.as_str())),
                wrap,
                &colors,
            );
        }
    };
    show(toggle.get());
    let events = cx.events.clone();
    row.mouse_pointer(MousePointer::POINTER).on_click(move |event, _| {
        event.stop_propagation();
        if event.app().selected_text().is_some_and(|t| !t.is_empty()) {
            return;
        }
        events.hold_for_disclosure();
        show(toggle.flip());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_git_hunks_share_the_exact_copy_snapshot() {
        let line = format!("+{}\n", "雪abc ".repeat(100));
        let raw = format!(
            "prefix\ndiff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,1 +1,1 @@\n-old\n{}\ndiff --git a/b b/b\nnew file mode 100644\n@@ -0,0 +1,1 @@\n+end\n@@ -2,1 +2,1 @@\n context\n\ndiff --git a/c b/c\nrename from c\nrename to d\n",
            line.repeat(200)
        );
        for (raw, share, open) in [
            (raw.clone(), true, true),
            (raw.clone(), false, false),
            (raw.replace('\n', "\r\n"), false, true),
            (raw.trim_end_matches('\n').to_owned(), false, true),
            ("diff --git a/a b/a\n@@ -0,0 +1,1 @@\n+x\n".to_owned(), false, true),
        ] {
            let old = parse_git(&raw, open);
            let (new, ranges) = parse_git_preview(&raw, open);
            let copy = CopyText::Shared(Rc::new(raw.clone()));
            assert_eq!(old.len(), new.len());
            for (index, (old, new)) in old.iter().zip(&new).enumerate() {
                let range = ranges.get(index).and_then(Option::as_ref);
                assert_eq!(
                    (&old.path, old.operation, old.added, old.removed, old.relative, old.has_diff),
                    (&new.path, new.operation, new.added, new.removed, new.relative, new.has_diff)
                );
                assert_eq!(old.text, patch_body(new, range, copy.as_str()));
                assert_eq!(range.is_some(), share && !old.text.is_empty());
                if let Some(range) = range {
                    let retained = copy.shared().unwrap();
                    assert_eq!(new.text.capacity(), 0);
                    assert!(std::ptr::eq(patch_body(new, Some(range), retained.as_str()), &retained[range.clone()]));
                }
            }
            assert_eq!(copy.as_str(), raw);
        }
    }

    #[test]
    fn git_range_headers_match_the_legacy_line_parser() {
        let lines = [
            "diff --git a/a b/b",
            "diff --git malformed",
            "new file mode 100644",
            "rename from x",
            "rename to y",
            "+++ b/z",
            "@@ -1,2 +2,3 @@",
            "+diff --git disguised",
            " @@ -hidden",
            "@@ -",
            "",
            "-old",
            "+雪",
            "context",
        ];
        let mut state = 0x12345678_u32;
        for _ in 0..400 {
            let mut raw = String::new();
            for _ in 0..100 {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                raw.push_str(lines[((state >> 16) as usize) % lines.len()]);
                raw.push('\n');
            }
            let old = parse_git(&raw, true);
            let new = parse_git(&raw, false);
            let ranges = git_hunk_ranges(&raw, new.len());
            assert_eq!(old.len(), new.len());
            for ((old, new), range) in old.iter().zip(&new).zip(&ranges) {
                assert_eq!(
                    (&old.path, old.operation, old.added, old.removed, old.relative, old.has_diff),
                    (&new.path, new.operation, new.added, new.removed, new.relative, new.has_diff)
                );
                assert_eq!(old.text, patch_body(new, range.as_ref(), &raw));
            }
        }
    }

    #[test]
    fn raw_patch_fragments_keep_context_and_counts() {
        let items = parse_patch(
            "*** Begin Patch\n*** Update File: src/один.rs\n*** Move to: b.rs\n@@ fn one\n keep\n-old\n+new\n@@\n+added\n*** End of File\n*** Delete File: x\n*** Add File: z\n+line\n*** End Patch",
            true,
        );
        assert_eq!(items.len(), 3);
        let f = &items[0];
        assert_eq!(f.path, "src/один.rs → b.rs");
        assert_eq!((f.added, f.removed, f.relative), (2, 1, true));
        assert_eq!(f.text, "@@ -1,2 +1,2 @@ fn one\n keep\n-old\n+new\n@@ -0,0 +1,1 @@\n+added\n");
        assert!(items[1].text.is_empty());
        assert!(!items[2].relative);
        assert_eq!(items[2].text, "@@ -0,0 +1,1 @@\n+line\n");
    }
    #[test]
    fn wide_relative_hunks_keep_counts_crlf_and_fallback_text() {
        let wide = "雪".repeat(100_000);
        for tail in ["", " context\r\n"] {
            let patch = format!(
                "*** Begin Patch\r\n*** Update File: a\r\n@@ label\r\n-{wide}\r\n+{wide}\r\n{tail}@@ next\r\n+last\r\n*** End Patch\r\n",
            );
            let files = parse_patch(&patch, true);
            let hunk_count = if tail.is_empty() { 1 } else { 2 };
            let tail = tail.replace('\r', "");
            let expected = format!("@@ -1,{hunk_count} +1,{hunk_count} @@ label\n-{wide}\n+{wide}\n{tail}@@ -0,0 +1,1 @@ next\n+last\n");
            assert_eq!(files[0].text, expected);
            assert_eq!((files[0].added, files[0].removed), (2, 1));
            assert!(parse_patch(&patch, false)[0].text.is_empty());
        }
    }

    #[test]
    fn git_numbers_and_content_that_looks_like_a_header_are_preserved() {
        let items = parse_git(
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -42 +42 @@\n---old\n+++new\ndiff --git a/b b/b\ndeleted file mode 100644\n--- a/b\n+++ /dev/null\n@@ -7 +6,0 @@\n-one\n",
            true,
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "@@ -42 +42 @@\n---old\n+++new\n");
        assert_eq!((items[0].added, items[0].removed), (1, 1));
        assert_eq!(items[1].operation, "−");
        assert!(items[1].text.starts_with("@@ -7"));
    }

    #[test]
    fn a_git_stat_uses_the_reported_counts_instead_of_its_scaled_bars() {
        let one = " src/a.rs | 4098 +++-\n 1 file changed, 4096 insertions(+), 2 deletions(-)\n";
        let many = " src/a.rs | 3 +++\n src/b.rs | 1 -\n 2 files changed, 3 insertions(+), 1 deletion(-)\n";
        assert_eq!(git_stat(one), Some(Stat { files: 1, path: Some("src/a.rs"), counts: (4096, 2) }));
        assert_eq!(git_stat(many), Some(Stat { files: 2, path: None, counts: (3, 1) }));
        assert_eq!(git_stat(" src/a.rs | 500 +++++\n[truncated]"), None);
    }

    #[test]
    fn closed_previews_count_changes_without_building_diff_bodies() {
        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@\n-old\n+new\n+more\n*** End Patch";
        let git = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -7 +7,2 @@\n-old\n+new\n+more\n";
        for files in [parse_patch(patch, false), parse_git(git, false)] {
            assert_eq!(files.len(), 1);
            let file = &files[0];
            assert_eq!((file.added, file.removed), (2, 1));
            assert!(file.has_diff && file.text.is_empty());
        }
    }
}
