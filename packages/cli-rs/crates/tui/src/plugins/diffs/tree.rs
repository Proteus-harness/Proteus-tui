//! Display and navigate the diff viewer's file tree.

use std::collections::{BTreeSet, HashMap};

use opencode_plugin::abi::interact::Interact;
use opencode_plugin::abi::v2;
use opencode_plugin::abi::{Click, Edges, Layout, Rgba, Span, Width, Wrap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Directory,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub id: usize,
    pub name: String,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub depth: usize,
    pub kind: Kind,
    pub file: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    pub roots: Vec<usize>,
    pub nodes: Vec<Node>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: usize,
    pub depth: usize,
    pub kind: Kind,
    pub name: String,
    pub file: Option<usize>,
}

pub type Expanded = BTreeSet<usize>;

/// `buildFileTree`: directories before files, then by name, then by insertion.
pub fn build<'a>(files: impl IntoIterator<Item = &'a str>) -> Tree {
    let mut tree = Tree::default();
    // Intern directory segments while building. A sorted insertion still shifts a whole sibling suffix
    // when a wide tree's directories arrive in reverse order.
    let mut directories = HashMap::new();
    let mut previous_directory: Option<(&str, usize, usize)> = None;
    for (file, path) in files.into_iter().enumerate() {
        // Adjacent changed files often share the same directory. Reuse its
        // already-interned node only if the rest is a single nonempty leaf.
        if let Some((prefix, parent, depth)) = previous_directory
            && let Some(rest) = path.strip_prefix(prefix).and_then(|rest| rest.strip_prefix('/'))
        {
            let leaf = rest.trim_end_matches('/');
            if !leaf.is_empty() && !leaf.contains('/') {
                add(&mut tree, leaf, Some(parent), depth, Some(file));
                continue;
            }
        }
        let mut parts = path.split('/').filter(|segment| !segment.is_empty()).enumerate().peekable();
        let mut parent = None;
        while let Some((depth, name)) = parts.next() {
            let leaf = parts.peek().is_none().then_some(file);
            let id = if leaf.is_some() {
                if let Some(parent) = parent {
                    // This nonempty final segment is preceded by an ASCII slash.
                    let end = path.trim_end_matches('/').len() - name.len() - 1;
                    previous_directory = Some((&path[..end], parent, depth));
                }
                add(&mut tree, name, parent, depth, leaf)
            } else {
                *directories.entry((parent, name)).or_insert_with(|| add(&mut tree, name, parent, depth, None))
            };
            parent = Some(id);
        }
    }
    drop(directories);
    let order = |tree: &Tree, ids: &mut Vec<usize>| {
        if ids.len() >= 64 && ids.iter().take(8).any(|&id| tree.nodes[id].name.len() >= 32) {
            order_wide_labels(tree, ids);
        } else {
            ids.sort_by(|left, right| compare(tree, *left, *right));
        }
    };
    if tree.roots.len() > 1 {
        let mut roots = std::mem::take(&mut tree.roots);
        order(&tree, &mut roots);
        tree.roots = roots;
    }
    for index in 0..tree.nodes.len() {
        if tree.nodes[index].children.len() < 2 {
            continue;
        }
        let mut children = std::mem::take(&mut tree.nodes[index].children);
        order(&tree, &mut children);
        tree.nodes[index].children = children;
    }
    tree
}

fn add(tree: &mut Tree, name: &str, parent: Option<usize>, depth: usize, file: Option<usize>) -> usize {
    let kind = if file.is_some() { Kind::File } else { Kind::Directory };
    let id = tree.nodes.len();
    tree.nodes.push(Node { id, name: name.to_owned(), parent, children: Vec::new(), depth, kind, file });
    let siblings = match parent {
        Some(parent) => &mut tree.nodes[parent].children,
        None => &mut tree.roots,
    };
    siblings.push(id);
    id
}

fn compare(tree: &Tree, left: usize, right: usize) -> std::cmp::Ordering {
    let (a, b) = (&tree.nodes[left], &tree.nodes[right]);
    (a.kind != Kind::Directory)
        .cmp(&(b.kind != Kind::Directory))
        .then_with(|| compare_utf16_names(&a.name, &b.name))
        .then(left.cmp(&right))
}

// Keep the baseline comparator and sort on the ordinary path.
#[cold]
#[inline(never)]
fn order_wide_labels(tree: &Tree, ids: &mut [usize]) {
    // The insertion ID breaks ties, so an unstable sort preserves exactly
    // the same order while not allocating scratch for a large sibling set.
    ids.sort_unstable_by(|&left, &right| {
        let (a, b) = (&tree.nodes[left], &tree.nodes[right]);
        if a.kind != b.kind {
            return compare(tree, left, right);
        }
        compare_utf16_names(&a.name, &b.name).then(left.cmp(&right))
    });
}

fn compare_utf16_names(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (Some((&first_a, a)), Some((&first_b, b))) = (a.split_first(), b.split_first()) else {
        return a.len().cmp(&b.len());
    };
    if first_a != first_b {
        return order_unequal_bytes(first_a, first_b);
    }
    let (a_groups, _) = a.as_chunks::<16>();
    let (b_groups, _) = b.as_chunks::<16>();
    let equal_groups = a_groups
        .iter()
        .zip(b_groups)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| a_groups.len().min(b_groups.len()));
    let start = equal_groups * 16;
    let Some((&left, &right)) = a[start..].iter().zip(&b[start..]).find(|(left, right)| left != right) else {
        return a.len().cmp(&b.len());
    };
    order_unequal_bytes(left, right)
}

fn order_unequal_bytes(left: u8, right: u8) -> std::cmp::Ordering {
    // UTF-8 and UTF-16 sort scalar prefixes alike except above the surrogate
    // gap: a supplementary scalar's high surrogate precedes U+E000..U+FFFF.
    // Those different ranges are recognizable from their first unequal byte.
    match (left, right) {
        (0xee..=0xef, 0xf0..=0xf4) | (0xf0..=0xf4, 0xee..=0xef) => right.cmp(&left),
        _ => left.cmp(&right),
    }
}

#[cfg(test)]
mod utf16_name_order_tests {
    use super::*;

    #[test]
    fn comparison_matches_utf16_across_equal_groups_and_the_surrogate_gap() {
        let samples = [
            "",
            "x",
            "é",
            "e\u{301}",
            "\u{d7ff}",
            "\u{e000}",
            "\u{f123}",
            "\u{ffff}",
            "🧭",
            "🧪",
            "\u{10000}",
            "\u{10ffff}",
        ];
        for count in [0, 1, 14, 15, 16, 17, 31, 32, 33, 62, 63, 64, 65, 127] {
            let prefix = "x".repeat(count);
            for a in samples {
                for b in samples {
                    let (a, b) = (format!("{prefix}{a}"), format!("{prefix}{b}"));
                    assert_eq!(compare_utf16_names(&a, &b), a.encode_utf16().cmp(b.encode_utf16()));
                }
            }
        }
    }

    #[test]
    fn adjacent_directory_reuse_preserves_repeated_slashes_and_duplicate_files() {
        let tree = build(["a///b/f", "a///b/g///", "a//b/f", "flat", "/a///b/g", "///"]);
        assert_eq!(ordered_files(&flatten(&tree, None)), [0, 2, 1, 4, 3]);
    }

    #[test]
    fn file_tree_mark_counts_a_closed_compressed_chain_once() {
        let tree = build(["src/deep/nested/a.txt", "src/deep/nested/b.txt", "README.md"]);
        let root = tree.roots[0];
        let folder = &tree.nodes[root];
        assert_eq!(folder.kind, Kind::Directory);
        assert_eq!(follow_mark(&tree, &Expanded::new(), Some(0)), (None, 2));
        assert_eq!(follow_mark(&tree, &Expanded::new(), None), (None, 2));
        let open = Expanded::from([root]);
        let rows = flatten(&tree, Some(&open));
        assert_eq!(rows[0].name, "src/deep/nested");
        assert_eq!(follow_mark(&tree, &open, Some(1)), (Some((2, rows[2].id)), 4));
        assert_eq!(first_file(&tree), Some(0));
    }

    #[test]
    fn adjacent_navigation_matches_collecting_all_file_indices() {
        for paths in [vec![], vec!["", "nested/a/b/z.rs", "/q.rs", "q.rs", "𐀀.rs", "\u{e000}.rs"], vec!["only.rs"]] {
            let tree = build(paths.iter().copied());
            let ordered = project(&tree, None, |_, _, node, _| node.file);
            for current in std::iter::once(None).chain((0..=paths.len()).map(Some)) {
                for (forward, offset) in [(false, -1), (true, 1)] {
                    assert_eq!(adjacent_file(&tree, current, forward), move_file(&ordered, current, offset));
                }
            }
        }
    }

    #[test]
    fn paths_keep_folder_precedence_duplicates_and_utf16_order() {
        let tree = build(["𐀀.rs", "\u{e000}.rs", "nested/abc.rs", "𐀀.rs", "\u{d7ff}.rs", "\u{d7ff}/sub.rs"]);
        assert_eq!(ordered_files(&flatten(&tree, None)), [2, 5, 4, 0, 3, 1]);
    }
}

/// Navigation consumes the same visible rows without materializing their labels.
fn visit<T, const LABELS: bool>(
    tree: &Tree,
    expanded: Option<&Expanded>,
    mut row: impl FnMut(usize, usize, &Node, &[&str]) -> std::ops::ControlFlow<T>,
) -> Option<T> {
    let mut branch = tree.roots.iter();
    let mut parents = Vec::new();
    let mut names = Vec::new();
    loop {
        let Some(&id) = branch.next() else {
            let Some(parent) = parents.pop() else { break };
            branch = parent;
            continue;
        };
        let node = &tree.nodes[id];
        let depth = parents.len();
        if node.kind == Kind::File {
            if let std::ops::ControlFlow::Break(found) = row(id, depth, node, &[&node.name]) {
                return Some(found);
            }
            continue;
        }
        let mut last = node;
        if LABELS {
            names.clear();
            names.push(node.name.as_str());
            last = compact_chain(tree, node, |child| names.push(child.name.as_str()));
        }
        if let std::ops::ControlFlow::Break(found) = row(id, depth, node, &names) {
            return Some(found);
        }
        if expanded.is_none_or(|expanded| expanded.contains(&id)) {
            // The count/mark pass only needs the compact chain's end when descending.
            if !LABELS {
                last = compact_chain(tree, node, |_| ());
            }
            parents.push(branch);
            branch = last.children.iter();
        }
    }
    None
}

fn compact_chain<'a>(tree: &'a Tree, mut node: &'a Node, mut segment: impl FnMut(&'a Node)) -> &'a Node {
    while let [only] = node.children.as_slice()
        && tree.nodes[*only].kind == Kind::Directory
    {
        node = &tree.nodes[*only];
        segment(node);
    }
    node
}

pub(super) fn project<T>(
    tree: &Tree,
    expanded: Option<&Expanded>,
    mut row: impl FnMut(usize, usize, &Node, &[&str]) -> Option<T>,
) -> Vec<T> {
    let mut rows = Vec::new();
    visit::<_, true>(tree, expanded, |id, depth, node, names| {
        rows.extend(row(id, depth, node, names));
        std::ops::ControlFlow::<()>::Continue(())
    });
    rows
}

/// Find the first selected row and count the visible nodes in one traversal.
pub(super) fn follow_mark(
    tree: &Tree,
    expanded: &Expanded,
    selected: Option<usize>,
) -> (Option<(usize, usize)>, usize) {
    let mut hit = None;
    let mut count = 0;
    visit::<_, false>(tree, Some(expanded), |id, _, node, _| {
        if hit.is_none() && selected.is_some() && node.file == selected {
            hit = Some((count, id));
        }
        count += 1;
        std::ops::ControlFlow::<()>::Continue(())
    });
    (hit, count)
}

/// First file in the same compact tree order as the cards.
pub(super) fn first_file(tree: &Tree) -> Option<usize> {
    visit::<_, false>(tree, None, |_, _, node, _| match node.file {
        Some(file) => std::ops::ControlFlow::Break(file),
        None => std::ops::ControlFlow::Continue(()),
    })
}

/// Navigate one file in tree order without collecting the indices or formatting labels.
pub(super) fn adjacent_file(tree: &Tree, current: Option<usize>, forward: bool) -> Option<usize> {
    let Some(current) = current else { return first_file(tree) };
    use std::ops::ControlFlow;

    let mut first = None;
    let mut previous = None;
    let mut after_current = false;
    let found = visit::<_, false>(tree, None, |_, _, node, _| {
        let Some(file) = node.file else { return ControlFlow::Continue(()) };
        first.get_or_insert(file);
        if after_current {
            return ControlFlow::Break(file);
        }
        if file == current {
            if !forward {
                return ControlFlow::Break(previous.unwrap_or(file));
            }
            after_current = true;
        }
        previous = Some(file);
        ControlFlow::Continue(())
    });
    found.or(if after_current { Some(current) } else { first })
}

/// `flattenFileTree`: every row, or with `expanded` only the rows under expanded directories.
pub fn flatten(tree: &Tree, expanded: Option<&Expanded>) -> Vec<Row> {
    project(tree, expanded, |id, depth, node, names| {
        Some(Row { id, depth, kind: node.kind, name: names.join("/"), file: node.file })
    })
}

/// Resolve a pointer's row without building the visible list or its labels.
/// Directories compacted into a parent's row have no row ID of their own.
pub(super) fn shown_node<'a>(tree: &'a Tree, expanded: &Expanded, id: usize) -> Option<&'a Node> {
    let compacted = |node: &Node| {
        node.kind == Kind::Directory
            && node.parent.is_some_and(|parent| tree.nodes[parent].children.as_slice() == [node.id])
    };
    let node = tree.nodes.get(id)?;
    if compacted(node) {
        return None;
    }
    let mut parent = node.parent;
    while let Some(id) = parent {
        let directory = &tree.nodes[id];
        // Only the visible head of a compact directory chain owns its toggle.
        if !compacted(directory) && !expanded.contains(&id) {
            return None;
        }
        parent = directory.parent;
    }
    Some(node)
}

/// The directories to expand so `file` shows (`fileTreeFileSelection`).
pub fn parents_of(tree: &Tree, file: usize) -> Option<Expanded> {
    let node = tree.nodes.iter().find(|node| node.kind == Kind::File && node.file == Some(file))?;
    Some(std::iter::successors(node.parent, |&parent| tree.nodes[parent].parent).collect())
}

/// `orderedPatchFileIndexes`: the files in tree order.
pub fn ordered_files(rows: &[Row]) -> Vec<usize> {
    rows.iter().filter_map(|row| row.file).collect()
}

/// `movePatchFileIndex`: `offset` files from `current` in `files`, clamped; the first when `current` is not there.
pub fn move_file(files: &[usize], current: Option<usize>, offset: i64) -> Option<usize> {
    let first = *files.first()?;
    let Some(index) = current.and_then(|current| files.iter().position(|&file| file == current)) else {
        return Some(first);
    };
    let last = files.len() as i64 - 1;
    Some(files[(index as i64 + offset).clamp(0, last) as usize])
}

pub fn all_expanded(tree: &Tree) -> Expanded {
    tree.nodes.iter().filter(|node| node.kind == Kind::Directory).map(|node| node.id).collect()
}

pub fn toggle(tree: &Tree, expanded: &Expanded, selected: usize) -> Expanded {
    let mut next = expanded.clone();
    if tree.nodes.get(selected).is_some_and(|node| node.kind == Kind::Directory) && !next.remove(&selected) {
        next.insert(selected);
    }
    next
}

/// Collapsed chains drop whole leading segments: "a/b/c/d" narrows to "…/c/d" (`truncateDirectoryChain`).
pub fn truncate_directory_chain(name: &str, max: i64) -> String {
    if width(name) <= max {
        return name.to_owned();
    }
    const PREFIX: &str = "…/";
    let mut kept = None;
    let mut used = width(PREFIX);
    for segment in name.rsplit('/') {
        let separator = usize::from(kept.is_some());
        let next = width(segment) + separator as i64;
        if used + next > max {
            break;
        }
        // The accepted segments form one original suffix, including any empty ones.
        let end = kept.unwrap_or(name.len());
        kept = Some(end - segment.len() - separator);
        used += next;
    }
    let Some(start) = kept else { return crate::dialogs::open::truncate_file_path(name, max) };
    let suffix = &name[start..];
    let mut label = String::with_capacity(PREFIX.len() + suffix.len());
    label.push_str(PREFIX);
    label.push_str(suffix);
    label
}

pub(crate) fn width(text: &str) -> i64 {
    unicode_width::UnicodeWidthStr::width(text) as i64
}

pub struct Item<'a> {
    pub file: &'a str,
    pub status: Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Added,
    Deleted,
    Modified,
    Unknown,
}

pub struct Pane<'a> {
    pub width: u16,
    pub files: &'a [Item<'a>],
    pub selected: Option<usize>,
    pub reviewed: &'a dyn Fn(usize) -> bool,
    pub expanded: &'a Expanded,
    pub source: &'a str,
    pub detail: Option<&'a str>,
    pub help: Option<String>,
    pub faint: Rgba,
    pub rail: Rgba,
}

pub fn row_id(row: &Row) -> String {
    node_id(row.id)
}

pub(super) fn node_id(id: usize) -> String {
    format!("t:{id}")
}

/// What a row of the tree shows: a row that shows the same is kept ([`v2::View::memo`]), so a view at 1,000 files
/// sends the host one keep a row, not the row.
#[derive(Clone, PartialEq)]
struct Line {
    indent: String,
    marker: &'static str,
    name: String,
    selected: bool,
    foreground: &'static str,
    status: &'static str,
    status_color: &'static str,
    faint: Rgba,
    rail: Rgba,
}

pub fn pane(input: &Pane<'_>, tree: &Tree, cx: &mut v2::View<'_>) -> v2::Node {
    let surface = "background.raised.base";
    let content_width = (i64::from(input.width) - 6).max(0);
    let reviewed_count = (0..input.files.len()).filter(|&file| (input.reviewed)(file)).count();
    let mut switch = vec![
        v2::Node::text([Span::new(input.source).bold()])
            .fg("text.action.secondary.base")
            .wrap(Wrap::None)
            .layout(Layout::default().shrink(false)),
    ];
    if let Some(detail) = input.detail {
        switch.push(
            v2::Node::text([Span::new(format!(" · {detail}"))])
                .fg("text.muted")
                .wrap(Wrap::None)
                .truncate()
                .layout(Layout::default().grow().min_width(0)),
        );
    }
    let header = v2::Node::row(vec![
        v2::Node::row(switch).layout(Layout::default().grow().min_width(0)).on_click(Click::command(super::SOURCE)),
        v2::Node::text([Span::new(format!("{reviewed_count}/{}", input.files.len()))])
            .fg("text.muted")
            .wrap(Wrap::None)
            .layout(Layout::default().shrink(false)),
    ])
    .gap(1)
    .layout(Layout::default().height(Width::Cells(1)).shrink(false).margin(Edges { bottom: 1, ..Edges::default() }));

    // Count first so the large widget items can be allocated at their final size,
    // then build them without staging a second list of full names.
    let (_, count) = follow_mark(tree, input.expanded, None);
    let mut rows = Vec::with_capacity(count);
    let indent_width = width("│ ");
    let [file, open, closed] = ["≡ ", "▼ ", "▶ "].map(|marker| (marker, width(marker)));
    visit::<_, true>(tree, Some(input.expanded), |id, depth, node, names| {
        let selected = node.file.is_some() && node.file == input.selected;
        let reviewed = node.file.is_some_and(|file| (input.reviewed)(file));
        let foreground = match () {
            _ if node.kind == Kind::Directory => "text.muted",
            _ if selected => "text.action.primary.selected",
            _ if reviewed => "text.muted",
            _ => "text.base",
        };
        let (marker, marker_width) = match node.kind {
            Kind::File => file,
            Kind::Directory if input.expanded.contains(&id) => open,
            Kind::Directory => closed,
        };
        let depth = (depth as i64).min(((content_width - 3) / 2).max(0)).max(0);
        let indent = "│ ".repeat(depth as usize);
        let name_width = content_width - depth * indent_width - marker_width;
        let name = row_label(node.kind, names, name_width);
        let item = node.file.and_then(|file| input.files.get(file));
        let (status, status_color) = match item.map(|item| item.status) {
            None => ("", "text.muted"),
            Some(_) if reviewed => ("✓", "text.muted"),
            Some(Status::Modified) => ("M", "text.muted"),
            Some(Status::Added) => ("A", "diff.text.added"),
            Some(Status::Deleted) => ("D", "diff.text.removed"),
            Some(Status::Unknown) => ("?", "text.muted"),
        };
        let line = Line {
            indent,
            marker,
            name,
            selected,
            foreground,
            status,
            status_color,
            faint: input.faint,
            rail: input.rail,
        };
        let id = node_id(id);
        rows.push(v2::ListItem::new(cx.memo(id.clone(), line.clone(), |_| row_node(id, &line, surface)), 1));
        std::ops::ControlFlow::<()>::Continue(())
    });
    // A windowed list, as the cards are: only the rows near the view are built, so 1,000 files stay within what the
    // host builds for one tree at once.
    let scroll = v2::Node::list(rows).with_id(super::TREE).layout(Layout::default().grow().min_height(Width::Cells(0)));

    let mut body = vec![header, scroll];
    if let Some(help) = &input.help {
        body.push(
            v2::Node::column(vec![
                v2::Node::text([Span::new(help.clone()).fg("text.base"), Span::new(" help").fg("text.muted")])
                    .wrap(Wrap::None)
                    .on_click(Click::command(super::HELP)),
            ])
            .padding_sides(Edges { top: 1, bottom: 1, ..Edges::default() })
            .layout(Layout::default().shrink(false)),
        );
    }
    let body = v2::Node::column(body)
        .bg(surface)
        .padding_sides(Edges { bottom: 1, left: 2, right: 2, ..Edges::default() })
        .layout(Layout::default().grow().min_width(0).min_height(Width::Cells(0)));
    v2::Node::column(vec![
        v2::Node::column(Vec::new()).bg(surface).layout(Layout::default().height(Width::Cells(1)).shrink(false)),
        body,
    ])
    .layout(
        Layout::default()
            .width(Width::Cells(input.width))
            .height(Width::Percent(100.0))
            .min_width(0)
            .min_height(Width::Cells(0))
            .shrink(false),
    )
}

fn row_label(kind: Kind, names: &[&str], width: i64) -> String {
    let joined;
    let name = match names {
        [name] => *name,
        _ => {
            joined = names.join("/");
            &joined
        }
    };
    match kind {
        Kind::Directory => truncate_directory_chain(name, width),
        Kind::File => crate::dialogs::open::truncate_file_path(name, width),
    }
}

fn row_node(id: String, line: &Line, surface: &'static str) -> v2::Node {
    let name = Span { bold: line.selected, ..Span::new(line.name.clone()) };
    v2::Node::row(vec![
        v2::Node::text([Span::new(line.indent.clone()).fg(line.rail), Span::new(line.marker).fg(line.faint)])
            .wrap(Wrap::None)
            .layout(Layout::default().shrink(false)),
        v2::Node::text([name])
            .fg(line.foreground)
            .wrap(Wrap::None)
            .truncate()
            .layout(Layout::default().grow().min_width(0).margin(Edges { right: 1, ..Edges::default() })),
        v2::Node::text([Span::new(line.status)])
            .fg(line.status_color)
            .wrap(Wrap::None)
            .layout(Layout::default().width(Width::Cells(1)).shrink(false)),
    ])
    .with_id(id)
    .bg(surface)
    .interact(Interact { pointer: true, hover: Some("background.raised.high".into()), ..Interact::default() })
    .layout(Layout::default().width(Width::Percent(100.0)).height(Width::Cells(1)).shrink(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_subtrees_keep_their_own_files_and_duplicate_file_order() {
        let tree = build(["/z//src/b", "a/src/b", "a/src/a", "a/src/b", "a/src", "///"]);
        assert_eq!(ordered_files(&flatten(&tree, None)), [2, 1, 3, 4, 0]);
    }

    #[test]
    fn direct_tree_labels_match_flattened_labels() {
        let tree = build([
            "/nested//entirely/compacted/🧭/control.rs",
            "desktop/one/e\u{301}.rs",
            "desktop/two/برنامه.rs",
            "desktop/two/really_long_program_name.rs",
            "C:\\repo\\a-long-filename.rs",
        ]);
        let flat = flatten(&tree, None);
        for width in [-1, 0, 1, 2, 7, 20, 40, 1_000] {
            let direct = project(&tree, None, |_, _, node, names| Some(row_label(node.kind, names, width)));
            let expected: Vec<_> = flat
                .iter()
                .map(|row| match row.kind {
                    Kind::Directory => truncate_directory_chain(&row.name, width),
                    Kind::File => crate::dialogs::open::truncate_file_path(&row.name, width),
                })
                .collect();
            assert_eq!(direct, expected);
        }
    }

    #[test]
    fn narrow_directory_chains_preserve_empty_segments_and_wide_suffixes() {
        assert_eq!(truncate_directory_chain("workspace//a//b/", 7), "…/a//b/");
        assert_eq!(truncate_directory_chain("workspace/東京/é", 8), "…/東京/é");
        assert_eq!(
            truncate_directory_chain("workspace/long-final-segment", 5),
            crate::dialogs::open::truncate_file_path("workspace/long-final-segment", 5)
        );
    }

    #[test]
    fn directory_chains_drop_leading_segments() {
        assert_eq!(truncate_directory_chain("a/b/c/d", 20), "a/b/c/d");
        assert_eq!(truncate_directory_chain("alpha/beta/gamma/delta", 14), "…/gamma/delta");
        assert_eq!(truncate_directory_chain("alpha/beta/gamma/delta", 8), "…/delta");
    }
}
