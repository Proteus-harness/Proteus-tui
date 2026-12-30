//! Compact patch and git-diff rows. Script changes still use the shared file blocks below.

mod proteus;

use opencode_local::cli_config::DiffWrap;
use opentui::widget::DiffView;

use super::dispatch::{
    Block, BlockTool, Header, ICON_WIDTH, Inline, InlineTool, Props, Status, content_width, fingerprint, format_path,
    number,
};
use super::output::Panel;
use crate::prelude::*;
use crate::routes::session::messages::list::{Context, RowEvent};

pub struct Patch {
    root: View,
    inline: InlineTool,
    details: View,
    fallback: Panel,
    shown: RefCell<Option<Shown>>,
    paints: Paints,
}

/// A closed row retains only its header and a key for the current store data.
#[derive(PartialEq)]
struct Shown {
    id: String,
    data: u64,
    status: Status,
    permission: bool,
    width: usize,
    wrap: WrapMode,
    open: bool,
}

/// A changed file, borrowed from the call's metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct File<'a> {
    pub kind: &'a str,
    pub relative_path: &'a str,
    pub patch: &'a str,
    pub additions: Option<f64>,
    pub deletions: Option<f64>,
}

/// A fingerprint of what [`file_blocks`] shows for `files`.
pub fn files_fingerprint(files: &[File<'_>]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};

    // The display key uses the file count followed by the same ordered row fields.
    // Feed them directly rather than building a parallel vector of borrowed tuples.
    let mut shown = DefaultHasher::new();
    files.len().hash(&mut shown);
    let counts = |count: Option<f64>| count.map(f64::to_bits);
    for file in files {
        (file.kind, file.relative_path, file.patch, counts(file.additions), counts(file.deletions)).hash(&mut shown);
    }
    shown.finish()
}

impl Patch {
    pub fn new(cx: &Context<'_>) -> Self {
        let inline = InlineTool::new(cx);
        let details = View::new(cx.app).column().shrink(0.0).padding_edge(Edge::Left, 3 + ICON_WIDTH).visible(false);
        let fallback = Panel::new(cx);
        let root = View::new(cx.app).column().shrink(0.0).child(inline.root()).child(fallback.root()).child(&details);
        Self { root, inline, details, fallback, shown: RefCell::default(), paints: Paints::default() }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        self.inline.restyle();
        self.fallback.restyle();
        self.paints.restyle(cx.theme);
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let id = format!("patch {} {}", props.message, props.part.id);
        let toggle = cx.toggles.switch();
        toggle.key(id.clone());
        let source = proteus::Source::read(props);
        let shown = Shown {
            id,
            data: source.fingerprint(props),
            status: props.status(),
            permission: props.permission,
            width: cx.content_width(),
            wrap: diff_layout(cx, content_width(cx)).1,
            open: toggle.get(),
        };
        if self.shown.borrow().as_ref() == Some(&shown) {
            return;
        }
        let preview = source.preview(cx, props, shown.open);
        let icon = match shown.status {
            Status::Error => "✗",
            Status::Unknown => "·",
            _ => "✓",
        };
        let mut inline = Inline::new(props, icon, &props.part.name, true);
        inline.spinner = matches!(shown.status, Status::Streaming | Status::Running);
        inline.text = preview.title;
        inline.counts = Some(preview.counts);
        inline.clickable = preview.clickable;
        inline.disclosure = preview.clickable.then_some(shown.open);
        inline.error_click = true;
        if shown.status == Status::Error && inline.error.as_deref().is_none_or(str::is_empty) {
            inline.error = Some("Инструмент завершился с ошибкой".to_owned());
        }
        let key = cx.lookup.key(props.message).filter(|_| inline.clickable);
        let events = cx.events.clone();
        self.inline.on_click(move || {
            let Some(key) = key else { return };
            events.hold_for_disclosure();
            toggle.flip();
            // Read the current call again. Never capture a second copy of the
            // patch or a stale result in a folded header's click handler.
            events.send(RowEvent::Switched(key));
        });

        self.paints.clear();
        self.details.clear();
        self.details.visible(false);
        if !shown.open && self.shown.borrow().as_ref().is_some_and(|last| last.open) {
            self.fallback.close();
        } else {
            self.fallback.clear();
        }
        if shown.open && inline.clickable {
            if preview.files.is_empty() {
                self.fallback.show(
                    &shown.id,
                    shown.width,
                    source.fallback(),
                    inline.error.as_deref(),
                    shown.status == Status::Error,
                );
            } else {
                self.details.visible(true);
                source.render(
                    cx,
                    &shown,
                    preview.files,
                    preview.raw_ranges,
                    inline.error.as_deref(),
                    &self.details,
                    &self.paints,
                );
            }
        }
        self.inline.set(inline);
        *self.shown.borrow_mut() = Some(shown);
    }
}

/// `PatchedFiles`: one block per file a patch, or a Code Mode script, changed, with its diff, or its counts when the
/// diff is missing (a deleted file, or a script's change past the size cap). A change without counts shows only its
/// path.
pub fn file_blocks(
    cx: &Context<'_>,
    files: &[File<'_>],
    view: DiffView,
    wrap: WrapMode,
    permission: bool,
    width: i64,
    paints: &Paints,
) -> Vec<BlockTool> {
    files
        .iter()
        .map(|file| {
            let block = path_block(cx, permission, width, label(file.kind), file.relative_path);
            let child = if file.patch.contains("@@") {
                let diff = opencode_ui::diff::view_painted(
                    cx.app,
                    cx.theme,
                    cx.syntax,
                    file.patch,
                    view,
                    opentui::syntax::filetype_for_path(file.relative_path),
                    wrap,
                    0,
                    paints,
                );
                Some(View::new(cx.app).padding_edge(Edge::Left, 1).padding_edge(Edge::Right, 1).child(&diff).as_any())
            } else {
                change_counts(file.additions, file.deletions).map(|counts| {
                    let text = Text::new(cx.app, "");
                    let painted = text.clone();
                    paints.add(cx.theme, move |theme| {
                        // The `<text>` has no fg: OpenTUI's default, white, in every theme.
                        let plain =
                            |text: &str| Span::styled(text.to_owned(), Style::new().fg(Color::rgb(255, 255, 255)));
                        let mut spans = Vec::new();
                        if !counts.additions.is_empty() {
                            spans.push(Span::styled(counts.additions.clone(), Style::new().fg(theme.diff.text.added)));
                        }
                        if !counts.additions.is_empty() && !counts.deletions.is_empty() {
                            spans.push(plain(" "));
                        }
                        if !counts.deletions.is_empty() {
                            spans
                                .push(Span::styled(counts.deletions.clone(), Style::new().fg(theme.diff.text.removed)));
                        }
                        spans.push(plain(counts.unit));
                        painted.set_text(spans);
                    });
                    text.as_any()
                })
            };
            if let Some(child) = child {
                block.children().add(&child);
                block.show_children(true);
            }
            block
        })
        .collect()
}

/// The line counts a change shows without its diff (`changeCounts`): "+2 lines", "-40 lines", "+5 -1 lines". None
/// where they are unknown or zero.
#[derive(Debug, PartialEq)]
pub struct Counts {
    pub additions: String,
    pub deletions: String,
    pub unit: &'static str,
}

pub fn change_counts(additions: Option<f64>, deletions: Option<f64>) -> Option<Counts> {
    let (additions, deletions) = (additions.unwrap_or(0.0), deletions.unwrap_or(0.0));
    if additions == 0.0 && deletions == 0.0 {
        return None;
    }
    let signed = |sign: &str, count: f64| if count > 0.0 { format!("{sign}{}", number(count)) } else { String::new() };
    Some(Counts {
        additions: signed("+", additions),
        deletions: signed("-", deletions),
        unit: if additions + deletions == 1.0 { " line" } else { " lines" },
    })
}

/// Keep a single numbered column at every width, including old profiles with a split view.
pub fn diff_layout(cx: &Context<'_>, _width: i64) -> (DiffView, WrapMode) {
    let config = cx.tui.config();
    let diffs = config.info.diffs.as_ref();
    let view = DiffView::Unified;
    let wrap = match diffs.and_then(|diffs| diffs.wrap) {
        Some(DiffWrap::None) => WrapMode::None,
        _ => WrapMode::Word,
    };
    (view, wrap)
}

fn path_block(cx: &Context<'_>, permission: bool, width: i64, label: &str, path: &str) -> BlockTool {
    let block = BlockTool::new(cx);
    block.set(Block {
        header: Header::Path { label: label.to_owned(), value: format_path(cx, Some(path)) },
        spinner: false,
        permission,
        error: None,
        clickable: false,
        width,
    });
    block
}

fn label(kind: &str) -> &'static str {
    match kind {
        "add" => "# Created",
        "delete" => "# Deleted",
        _ => "← Patched",
    }
}

/// Edit, patch and script calls share a file format, but only scripts can
/// omit the diff or counts. Only patch metadata accepts legacy aliases.
pub(super) enum Changes {
    Patch,
    Script,
}

impl Changes {
    pub(super) fn files(self, value: Option<&Value>) -> impl Iterator<Item = File<'_>> {
        value.and_then(Value::as_array).into_iter().flatten().filter_map(move |item| {
            let file = item.as_object()?;
            let text = |key: &str| file.get(key).and_then(Value::as_str);
            let number = |key: &str| file.get(key).and_then(opencode_ui::tool_info::finite_number);
            let status = match text("status") {
                Some("added") => Some("add"),
                Some("deleted") => Some("delete"),
                Some("modified") => Some("update"),
                _ => None,
            };
            let (kind, relative_path) = match self {
                Self::Patch => (text("type").or(status)?, text("file").or(text("relativePath"))?),
                Self::Script => (status?, text("file")?),
            };
            if kind.is_empty() || relative_path.is_empty() {
                return None;
            }
            let patch = text("patch");
            let additions = number("additions");
            let deletions = number("deletions");
            if matches!(self, Self::Patch)
                && (text("filePath") == Some("") || patch.is_none() || additions.is_none() || deletions.is_none())
            {
                return None;
            }
            Some(File { kind, relative_path, patch: patch.unwrap_or_default(), additions, deletions })
        })
    }
}

pub fn parse_files(value: Option<&Value>) -> Vec<File<'_>> {
    Changes::Patch.files(value).collect()
}

pub fn parse_script_changes(value: Option<&Value>) -> Vec<File<'_>> {
    Changes::Script.files(value).collect()
}

fn applied(value: Option<&Value>) -> Vec<(&str, &str)> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let kind = item.get("type")?.as_str().filter(|kind| !kind.is_empty())?;
            let resource = item.get("resource")?.as_str().filter(|resource| !resource.is_empty())?;
            Some((kind, resource))
        })
        .collect()
}

fn targets(patch: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut at = 0;
    while let Some(start) = patch[at..].find("*** ") {
        at += start + 4;
        let line =
            ["Add", "Update", "Delete"].iter().find_map(|kind| patch[at..].strip_prefix(kind)?.strip_prefix(" File: "));
        let Some(line) = line else { continue };
        let end = line.find(['\r', '\n']).unwrap_or(line.len());
        if end == 0 {
            continue;
        }
        // JavaScript's `trim`: a byte order mark goes, U+0085 stays.
        targets.push(line[..end].trim_matches(opencode_api::js::is_whitespace).to_owned());
        at = patch.len() - line.len() + end;
    }
    targets
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{applied, parse_files, targets};

    #[test]
    fn file_display_key_matches_the_ordered_field_sequence() {
        use super::{File, files_fingerprint, fingerprint};

        let files = [
            File { kind: "add", relative_path: "a.rs", patch: "+β", additions: Some(-0.0), deletions: None },
            File {
                kind: "update",
                relative_path: "dir/x",
                patch: "-a\n+b",
                additions: Some(1.0),
                deletions: Some(1.0),
            },
        ];
        let rows: Vec<_> = files
            .iter()
            .map(|f| (f.kind, f.relative_path, f.patch, f.additions.map(f64::to_bits), f.deletions.map(f64::to_bits)))
            .collect();
        for n in 0..=files.len() {
            assert_eq!(files_fingerprint(&files[..n]), fingerprint(&rows[..n].to_vec()));
        }
        assert_ne!(files_fingerprint(&files), files_fingerprint(&[files[1].clone(), files[0].clone()]));
    }

    #[test]
    fn scripts_allow_partial_changes_but_not_patch_aliases() {
        let files = json!([
            {"file":"partial", "status":"added", "filePath":""},
            {"file":"legacy", "type":"move", "patch":"", "additions":1, "deletions":0},
            {"file":"both", "type":"add", "status":"deleted", "patch":"@@", "additions":0, "deletions":2},
        ]);
        let script = super::parse_script_changes(Some(&files));
        let patch = parse_files(Some(&files));
        assert_eq!(script.len(), 2);
        assert_eq!((script[0].relative_path, script[0].patch, script[0].additions), ("partial", "", None));
        assert_eq!(script[1].kind, "delete");
        assert_eq!(patch.len(), 2);
        assert_eq!((patch[0].relative_path, patch[0].kind, patch[1].kind), ("legacy", "move", "add"));
    }

    #[test]
    fn targets_match_the_patch_headers() {
        let patch = "*** Begin Patch\n*** Add File: a.rs\n+x\n*** Update File:  b.rs \r\n*** Delete File: \n*** Move File: c\n*** Delete File: d.rs";
        assert_eq!(targets(patch), ["a.rs", "b.rs", "d.rs"]);
        assert_eq!(targets("*** Add File: \u{feff}a.rs\u{85}\n"), ["a.rs\u{85}"]);
        assert!(targets("").is_empty());
    }

    #[test]
    fn files_and_applied_parse_as_ts_does() {
        let files = json!([
            { "file": "a.rs", "type": "add", "patch": "@@", "additions": 1, "deletions": 0 },
            { "relativePath": "b.rs", "status": "deleted", "patch": "", "additions": 0, "deletions": 3 },
            { "file": "c.rs", "status": "renamed", "patch": "", "additions": 0, "deletions": 0 },
            { "file": "d.rs", "type": "update", "additions": 0, "deletions": 0 },
        ]);
        let files = parse_files(Some(&files));
        assert_eq!(
            files.iter().map(|file| (file.kind, file.relative_path, file.deletions)).collect::<Vec<_>>(),
            [("add", "a.rs", Some(0.0)), ("delete", "b.rs", Some(3.0))]
        );
        assert_eq!(applied(Some(&json!([{ "type": "add", "resource": "x" }, { "type": "add" }, 1]))), [("add", "x")]);
    }
}
