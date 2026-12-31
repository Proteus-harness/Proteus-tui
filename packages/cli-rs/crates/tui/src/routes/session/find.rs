//! Plain case-insensitive text search over loaded session prompts, assistant text, and compaction summaries.

use std::borrow::Cow;
use std::sync::Arc;

use opencode_api::generated::{SessionMessageAssistantContentItem, SessionMessageInfo};
use opencode_store::MessageKey;
use opencode_ui::theme::Theme;
use opentui::style::Span;
use opentui::widget::InlineSpan;
use regex::{Regex, RegexBuilder};
use unicode_width::UnicodeWidthChar;

use super::messages::{
    compaction,
    list::{Messages, Part, Spec},
};

/// Synthetic fence language tagged onto untagged code blocks (plain fences and indented code)
/// while Find is open, so `Markdown::code_block_renderer` receives them without changing code text.
pub const PLAIN_FENCE_LANG: &str = "_opencode_find_plain";

/// Which part of a message a match belongs to, keyed like its transcript anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FindPartId {
    Message,
    Text(usize),
}

/// Stable identifier of a searchable transcript part across syncs and window shifts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FindPartKey {
    pub message_id: String,
    pub part: FindPartId,
}

impl FindPartKey {
    pub fn message(message_id: impl Into<String>) -> Self {
        Self { message_id: message_id.into(), part: FindPartId::Message }
    }

    pub fn text(message_id: impl Into<String>, ordinal: usize) -> Self {
        Self { message_id: message_id.into(), part: FindPartId::Text(ordinal) }
    }
}

/// Borrowed transcript key used during a store scan, promoted only when retained.
pub(super) struct FindPartRef<'a> {
    physical: MessageKey,
    message_id: &'a str,
    part: FindPartId,
}

impl FindPartRef<'_> {
    // Only assistant text mutations are certified by their exact row key.
    pub(super) fn text_message(&self) -> Option<MessageKey> {
        matches!(self.part, FindPartId::Text(_)).then_some(self.physical)
    }

    pub(super) fn into_key(self) -> FindPartKey {
        FindPartKey { message_id: self.message_id.to_owned(), part: self.part }
    }

    pub(super) fn copy_into(self, key: &mut FindPartKey) {
        self.message_id.clone_into(&mut key.message_id);
        key.part = self.part;
    }
}

/// A user prompt, assistant text part, or compaction summary in transcript order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindPart {
    pub key: FindPartKey,
    pub text: String,
    pub markdown: bool,
}

/// One occurrence inside a transcript part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindMatch {
    pub key: FindPartKey,
    pub occurrence: usize,
}

/// Every match in transcript order, held per part: each part with matches and the running total of matches through
/// it. A one-letter query matches hundreds of thousands of times, but in only as many parts as the session has.
#[derive(Debug, Default)]
pub struct FindList(Vec<(FindPartKey, usize)>);

impl FindList {
    pub(super) fn from_counts(counts: impl IntoIterator<Item = (FindPartKey, usize)>) -> Self {
        let mut list = Self::default();
        list.extend_counts(counts);
        list
    }

    pub(super) fn replace_counts(
        &mut self,
        minimum_hits: usize,
        counts: impl IntoIterator<Item = (FindPartKey, usize)>,
    ) {
        let counts = counts.into_iter();
        // Reuse only when we won't grow or keep storage from a bigger search.
        if minimum_hits >= self.0.len() && counts.size_hint().1.is_some_and(|max_hits| max_hits <= self.0.capacity()) {
            self.0.clear();
            self.extend_counts(counts);
        } else {
            *self = Self::from_counts(counts);
        }
    }

    fn extend_counts(&mut self, counts: impl IntoIterator<Item = (FindPartKey, usize)>) {
        // Do not collect in place: a cold plan can hold an entire transcript of zero-hit entries.
        let mut total = 0;
        for (key, count) in counts {
            if count > 0 {
                total += count;
                self.0.push((key, total));
            }
        }
    }

    pub fn total(&self) -> usize {
        self.0.last().map_or(0, |(_, end)| *end)
    }

    /// The match at `index`, counting from the first part's first occurrence.
    pub fn get(&self, index: usize) -> Option<FindMatch> {
        let at = self.0.partition_point(|(_, end)| *end <= index);
        let (key, _) = self.0.get(at)?;
        Some(FindMatch { key: key.clone(), occurrence: index - self.start(at) })
    }

    /// Where `wanted` is, if its part still has that many occurrences.
    pub fn position(&self, wanted: &FindMatch) -> Option<usize> {
        let at = self.0.iter().position(|(key, _)| *key == wanted.key)?;
        let index = self.start(at) + wanted.occurrence;
        (index < self.0[at].1).then_some(index)
    }

    fn start(&self, at: usize) -> usize {
        at.checked_sub(1).map_or(0, |before| self.0[before].1)
    }
}

#[cfg(test)]
mod match_list_replacement_tests {
    use super::*;

    #[test]
    fn a_dense_refresh_keeps_storage_and_a_sparse_query_releases_it() {
        let counts = || (0..200).map(|i| (FindPartKey::text(format!("msg_{i}"), 2), 1 + i % 4));
        let mut list = FindList::from_counts(counts());
        let allocation = list.0.as_ptr();
        list.replace_counts(200, counts());
        assert_eq!(list.0.as_ptr(), allocation);
        assert_eq!(list.0, FindList::from_counts(counts()).0);

        let one_hit = || counts().enumerate().map(|(at, (key, _))| (key, usize::from(at == 165)));
        list.replace_counts(1, one_hit());
        let expected = FindList::from_counts(one_hit());
        assert_eq!(list.0, expected.0);
        assert_eq!(list.0.capacity(), expected.0.capacity());

        list.replace_counts(0, counts().map(|(key, _)| (key, 0)));
        assert_eq!(list.total(), 0);
        assert_eq!(list.0.capacity(), 0);
    }
}

/// Half-open UTF-8 byte range inside a text string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FindRange {
    pub start: usize,
    pub end: usize,
}

/// Compiled case-insensitive literal search pattern. Queries differing only in case or surrounding
/// whitespace share the same `key` and compare equal so the active match survives them.
#[derive(Clone, Debug)]
pub struct FindPattern {
    pub key: String,
    regex: Arc<Regex>,
}

impl PartialEq for FindPattern {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for FindPattern {}

impl FindPattern {
    pub(super) fn compile(key: String) -> Option<Self> {
        let regex = RegexBuilder::new(&regex::escape(&key)).case_insensitive(true).build().ok()?;
        Some(Self { key, regex: Arc::new(regex) })
    }

    /// Test visibility without counting or collecting every match.
    pub(super) fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text)
    }

    pub(super) fn count(&self, text: &str) -> usize {
        if text.len() >= 128
            && let &[needle] = self.regex.as_str().as_bytes()
            && let Some(count) = self.count_dense_literal(text, needle)
        {
            return count;
        }
        self.regex.find_iter(text).count()
    }

    // Keep the general Regex loop separate from the bulk path.
    #[inline(never)]
    fn count_dense_literal(&self, mut text: &str, needle: u8) -> Option<usize> {
        let (lower, upper) = (needle.to_ascii_lowercase(), needle.to_ascii_uppercase());
        const BLOCK: usize = 4096;
        let looks_dense = |bytes: &[u8]| {
            if bytes.len() < 128 {
                return false;
            }
            let head = &bytes[..bytes.len().min(512)];
            // Prove enough actual matches to pay for counting the full block,
            // not merely that a match was found near a sampled boundary.
            let enough = bytes.len().min(BLOCK).div_ceil(96).max(4);
            let mut hits = memchr::memchr2_iter(lower, upper, head);
            hits.nth(3).is_some_and(|at| at < 128) && (enough == 4 || hits.nth(enough - 5).is_some())
        };
        let bytes = text.as_bytes();
        if !looks_dense(bytes) || (bytes.len() > BLOCK && !looks_dense(&bytes[bytes.len() / 2..])) {
            return None;
        }
        // A one-byte literal matches one character and has no overlap or
        // context. Count ASCII blocks in bulk, keeping Regex for Unicode and
        // sparse blocks. Bound each probe's effect if only one region is dense.
        let mut count = 0;
        let mut dense = true;
        loop {
            let (part, rest) = text.split_at(text.floor_char_boundary(BLOCK));
            count += if dense && part.is_ascii() {
                let bytes = part.as_bytes();
                let count = memchr::memchr_iter(lower, bytes).count();
                if lower == upper { count } else { count + memchr::memchr_iter(upper, bytes).count() }
            } else {
                self.regex.find_iter(part).count()
            };
            if rest.is_empty() {
                return Some(count);
            }
            dense = looks_dense(rest.as_bytes());
            text = rest;
        }
    }
}

/// Plain, case-insensitive text; surrounding whitespace in the query is ignored.
pub fn find_pattern(query: &str) -> Option<FindPattern> {
    FindPattern::compile(find_key(query)?)
}

pub(super) fn find_key(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Lowercased so queries that differ only in case compare equal by key. A character whose
    // lowercase form expands (such as İ -> i + U+0307) stays as typed so case-folding matches it.
    Some(
        trimmed
            .chars()
            .map(|ch| {
                let mut lower = ch.to_lowercase();
                match (lower.next(), lower.next()) {
                    (Some(folded), None) => folded,
                    _ => ch,
                }
            })
            .collect(),
    )
}

/// Non-overlapping occurrences in UTF-8 byte order.
pub fn find_ranges(text: &str, pattern: Option<&FindPattern>) -> Vec<FindRange> {
    let Some(pattern) = pattern else { return Vec::new() };
    pattern.regex.find_iter(text).map(|found| FindRange { start: found.start(), end: found.end() }).collect()
}

/// Searchable text in transcript order: prompts, assistant text, and compaction summaries, not
/// reasoning or tool output.
pub fn find_parts(specs: &[Spec], lookup: Messages<'_>) -> Vec<FindPart> {
    let mut parts = Vec::new();
    visit_parts(specs, lookup, |key, text, markdown| {
        parts.push(FindPart { key: key.into_key(), text: text.to_owned(), markdown })
    });
    parts
}

/// Visit the source in place. Only a caller that needs to keep a part past the store read must copy it.
pub(super) fn visit_parts(specs: &[Spec], lookup: Messages<'_>, mut visit: impl FnMut(FindPartRef<'_>, &str, bool)) {
    // Text ordinals usually increase within one assistant message. Resume at the
    // previous part instead of scanning from the first item for every ordinal.
    let mut current = None;
    let mut next = 0;
    let mut parts = [].iter();
    for spec in specs {
        match spec {
            Spec::Message(key) => {
                let Some(message) = lookup.get(*key) else { continue };
                match message {
                    SessionMessageInfo::User(user) if !user.text.is_empty() => {
                        visit(FindPartRef { physical: *key, message_id: &user.id.0, part: FindPartId::Message }, &user.text, false);
                    }
                    SessionMessageInfo::Compaction(compaction) => {
                        let text = compaction::summary_text(compaction);
                        if !text.is_empty() {
                            visit(FindPartRef { physical: *key, message_id: message.id(), part: FindPartId::Message }, text, true);
                        }
                    }
                    _ => {}
                }
            }
            Spec::Part { message, part: Part::Text(ordinal) } => {
                let Some(assistant) = lookup.assistant(*message) else { continue };
                if current != Some(*message) || *ordinal < next {
                    current = Some(*message);
                    next = 0;
                    parts = assistant.content.iter();
                }
                let mut texts = parts.by_ref().filter_map(|part| match part {
                    SessionMessageAssistantContentItem::Text(text) => Some(text),
                    _ => None,
                });
                let Some(text) = texts.nth(*ordinal - next) else {
                    current = None;
                    continue;
                };
                next = *ordinal + 1;
                let trimmed = text.text.trim();
                if !trimmed.is_empty() {
                    visit(FindPartRef { physical: *message, message_id: &assistant.id.0, part: FindPartId::Text(*ordinal) }, trimmed, true);
                }
            }
            _ => {}
        }
    }
}

/// Each part's matches, counted by `count_part` over its rendered text model.
pub fn find_matches(
    parts: &[FindPart],
    pattern: Option<&FindPattern>,
    mut count_part: impl FnMut(&FindPart, &FindPattern) -> usize,
) -> FindList {
    let Some(pattern) = pattern else { return FindList::default() };
    FindList::from_counts(parts.iter().filter_map(|part| {
        let count = count_part(part, pattern);
        (count > 0).then(|| (part.key.clone(), count))
    }))
}

/// Exact ASCII literal matches, no intermediate per-hit range array. Keep separate spans for adjacent
/// hits as the ordinary painter does; reserve the actual number of gaps and hits.
#[cold]
pub(super) fn paint_dense_user_find<'a>(
    source: &'a str,
    pattern: &FindPattern,
    current: Option<usize>,
    theme: &Theme,
) -> Option<(Vec<Span<'a>>, Option<usize>)> {
    // The caller's `linked` would produce one raw span without a scheme candidate.
    // Keep every URL and styled/multi-span case on that original route.
    let &[needle] = pattern.regex.as_str().as_bytes() else { return None };
    if !needle.is_ascii_alphanumeric() {
        return None;
    }
    let bytes = source.as_bytes();
    let lower = needle.to_ascii_lowercase();
    let upper = needle.to_ascii_uppercase();
    let dense = |start| memchr::memchr2_iter(lower, upper, &bytes[start..][..4096]).nth(127).is_some();
    if bytes.len() < 64 * 1024 || !dense(0) || !dense(bytes.len() / 2) || !source.is_ascii() || source.contains("http") {
        return None;
    }
    let matches = || memchr::memchr2_iter(lower, upper, bytes);
    let mut pieces = 0;
    let mut end = 0;
    for start in matches() {
        pieces += 1 + usize::from(end < start);
        end = start + 1;
    }
    pieces += usize::from(end < bytes.len());
    let mut out = Vec::with_capacity(pieces);
    let piece = |from, to| Span::raw(&source[from..to]);
    let mut end = 0;
    let mut offset = None;
    for (index, start) in matches().enumerate() {
        if end < start {
            out.push(piece(end, start));
        }
        let mut matched = piece(start, start + 1);
        if current == Some(index) {
            matched.style.fg = Some(theme.find.text.current);
            matched.style.bg = Some(theme.find.background.current);
            offset = Some(start);
        } else {
            matched.style.bg = Some(theme.find.background.r#match);
        }
        out.push(matched);
        end = start + 1;
    }
    if end < bytes.len() {
        out.push(piece(end, bytes.len()));
    }
    Some((out, offset))
}

/// Splits spans at `ranges` (byte offsets into their joined text) and paints each covered piece
/// with the find match or current-match colors.
pub fn paint_spans<'a>(
    spans: Vec<Span<'a>>,
    ranges: &[FindRange],
    first_occurrence: usize,
    current: Option<usize>,
    theme: &Theme,
) -> Vec<Span<'a>> {
    paint_ranges(spans, ranges, first_occurrence, current, theme, |span| span)
}

/// Splits `InlineSpan`s at `ranges` and paints covered pieces, preserving links, click targets,
/// and inline attributes.
pub fn paint_inline_spans(
    spans: Vec<InlineSpan>,
    ranges: &[FindRange],
    first_occurrence: usize,
    current: Option<usize>,
    theme: &Theme,
) -> Vec<InlineSpan> {
    paint_ranges(spans, ranges, first_occurrence, current, theme, |inline| &mut inline.span)
}

fn paint_ranges<'a, T: Clone>(
    mut spans: Vec<T>,
    ranges: &[FindRange],
    first_occurrence: usize,
    current: Option<usize>,
    theme: &Theme,
    text: impl Fn(&mut T) -> &mut Span<'a>,
) -> Vec<T> {
    if ranges.is_empty() {
        return spans;
    }
    let paint = |piece: &mut T, index| {
        let style = &mut text(piece).style;
        if current == Some(first_occurrence + index) {
            style.fg = Some(theme.find.text.current);
            style.bg = Some(theme.find.background.current);
        } else {
            style.bg = Some(theme.find.background.r#match);
        }
    };
    let slice = |span: &T, content: &Cow<'a, str>, range: std::ops::Range<usize>| {
        let mut piece = span.clone();
        text(&mut piece).content = match content {
            Cow::Borrowed(source) => Cow::Borrowed(&source[range]),
            Cow::Owned(source) => Cow::Owned(source[range].to_owned()),
        };
        piece
    };
    if let [span] = spans.as_mut_slice() {
        if let [range] = ranges
            && range.start == 0
        {
            let len = text(span).content.len();
            if len != 0 && range.end >= len {
                paint(span, 0);
                return spans;
            }
        }
        if let [range] = ranges
            && range.start >= 64 * 1024
        {
            let content = &text(span).content;
            let len = content.len();
            let end = range.end.min(len);
            if range.start < end
                && matches!(content, Cow::Owned(source)
                    if source.capacity().saturating_sub(range.start) <= 4096
                        && source.is_char_boundary(range.start)
                        && source.is_char_boundary(end))
            {
                // Keep the large unpainted prefix in the original allocation.
                let content = std::mem::take(&mut text(span).content);
                let mut found = slice(span, &content, range.start..end);
                paint(&mut found, 0);
                let tail = (end < len).then(|| slice(span, &content, end..len));
                let Cow::Owned(mut prefix) = content else { unreachable!("checked owned source") };
                prefix.truncate(range.start);
                text(span).content = Cow::Owned(prefix);
                spans.push(found);
                spans.extend(tail);
                return spans;
            }
        }
        // Do the exact-sizing pass only when nearby matches share boundaries.
        // Separated hits already need roughly two pieces per match.
        if ranges.len() >= 16
            && ranges[..ranges.len().min(16)].windows(2).any(|pair| pair[0].end == pair[1].start)
            && let Some(pieces) = single_span_pieces(ranges, text(span).content.len())
        {
            let content = std::mem::take(&mut text(span).content);
            let mut out = Vec::with_capacity(pieces);
            let mut start = 0;
            for (index, range) in ranges.iter().enumerate() {
                if start < range.start {
                    out.push(slice(span, &content, start..range.start));
                }
                let mut found = slice(span, &content, range.start..range.end);
                paint(&mut found, index);
                out.push(found);
                start = range.end;
            }
            if start < content.len() {
                out.push(slice(span, &content, start..content.len()));
            }
            return out;
        }
    }
    // find_ranges produces ordered, non-overlapping matches. Keep the original indices
    // across span boundaries, and keep accepting hand-built lists in caller order.
    let ordered = ranges.is_sorted_by_key(|range| range.start);
    let mut remaining = ranges.iter().enumerate().peekable();
    let mut out = Vec::with_capacity(spans.len() + ranges.len() * 2);
    let mut offset = 0usize;
    for mut span in spans {
        let start = offset;
        offset += text(&mut span).content.len();
        while remaining.next_if(|(_, range)| range.end <= start).is_some() {}
        let mut covering = remaining
            .clone()
            .take_while(|(_, range)| !ordered || range.start < offset)
            .filter(|(_, range)| range.start < offset && range.end > start)
            .peekable();
        let Some(&(index, range)) = covering.peek() else {
            out.push(span);
            continue;
        };
        if start < offset && range.start <= start && range.end >= offset && covering.clone().nth(1).is_none() {
            paint(&mut span, index);
            out.push(span);
            continue;
        }
        // Clone only the style, link and inline metadata, never the whole source text per piece.
        let content = std::mem::take(&mut text(&mut span).content);
        let part = |from, to| slice(&span, &content, from - start..to - start);
        let mut pos = start;
        for (index, range) in covering {
            let cut_start = range.start.max(start);
            let cut_end = range.end.min(offset);
            if cut_start > pos {
                out.push(part(pos, cut_start));
            }
            if cut_end > cut_start {
                let mut piece = part(cut_start, cut_end);
                paint(&mut piece, index);
                out.push(piece);
            }
            pos = cut_end;
        }
        if pos < offset {
            out.push(part(pos, offset));
        }
    }
    out
}

/// Ordered interior matches in a single span need one piece each plus the actual gaps.
fn single_span_pieces(ranges: &[FindRange], len: usize) -> Option<usize> {
    let mut pieces = ranges.len();
    let mut end = 0;
    for range in ranges {
        if range.start < end || range.end <= range.start || range.end > len {
            return None;
        }
        pieces += usize::from(end != range.start);
        end = range.end;
    }
    Some(pieces + usize::from(end < len))
}

/// Visual row (0-based) from the top of a word-wrapped text widget showing `byte_offset`.
pub fn wrapped_row(text: &str, byte_offset: usize, width: u16) -> u32 {
    let target = byte_offset.min(text.len());
    if width == 0 {
        return text[..target].bytes().filter(|&byte| byte == b'\n').count() as u32;
    }
    let max_width = usize::from(width);
    let mut row = 0u32;
    let mut offset = 0usize;
    for line in text.split('\n') {
        let line_end = offset + line.len();
        if target <= line_end {
            let target = target - offset;
            if line.len() >= 512
                && let Some(local) = wide_first_word_row(line, target, max_width)
            {
                return row + local;
            }
            return row + wrapped_line_row(line, target, max_width);
        }
        row += wrapped_line_count(line, max_width);
        offset = line_end + 1;
    }
    row
}

/// Resolve an offset inside the first unbroken printable ASCII word. It starts
/// at column zero, and later text cannot affect the row of this byte.
#[inline(never)]
fn wide_first_word_row(line: &str, target: usize, width: usize) -> Option<u32> {
    let through = target.min(line.len() - 1);
    let bytes = &line.as_bytes()[..=through];
    // Ordinary prose and a mixed-width token near the target can both
    // decline without checking the full prefix.
    let (rest, tail) = bytes.split_at(bytes.len().saturating_sub(128));
    let plain = |chunk: &[u8]| chunk.iter().fold(true, |all, &byte| all & (b'!'..=b'~').contains(&byte));
    (plain(tail) && rest.chunks(128).all(plain)).then(|| (through / width) as u32)
}

fn wrapped_line_count(line: &str, max_width: usize) -> u32 {
    // ASCII cells take at most one column here, except for tabs. A preceding
    // line that already fits needs no word layout to count as one row.
    if line.is_empty() || (line.len() <= max_width && line.is_ascii() && !line.contains('\t')) {
        return 1;
    }
    wrapped_line_row(line, line.len(), max_width) + 1
}

/// Word-wrapped row offset of `target` (byte offset within one logical line without `\n`).
fn wrapped_line_row(line: &str, target: usize, max_width: usize) -> u32 {
    if target >= 128
        && let Some(prefix) = printable_wrap_prefix(line, target)
    {
        return wrapped_line_row_impl::<true>(prefix, target, max_width);
    }
    wrapped_line_row_impl::<false>(line, target, max_width)
}

/// Include the end of the target's word: its width determines the pre-wrap.
fn printable_wrap_prefix(line: &str, target: usize) -> Option<&str> {
    let bytes = line.as_bytes();
    let printable = |chunk: &[u8]| chunk.iter().fold(true, |all, &b| all & (b' '..=b'~').contains(&b));
    if !printable(&bytes[..32]) || !printable(&bytes[target - 32..target]) {
        return None;
    }
    let end = memchr::memchr2(b' ', b'\t', &bytes[target..]).map_or(line.len(), |at| target + at + 1);
    if end > u32::MAX as usize || !bytes[32..end].chunks(128).all(printable) {
        return None;
    }
    Some(&line[..end])
}

fn wrapped_line_row_impl<const PRINTABLE: bool>(line: &str, target: usize, max_width: usize) -> u32 {
    let mut row = 0u32;
    let mut col = 0usize;
    let mut index = 0usize;
    let bytes = line.as_bytes();
    while index < line.len() {
        let is_space = bytes[index] == b' ' || bytes[index] == b'\t';
        let token_start = index;
        if is_space {
            while index < line.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
                index += 1;
            }
        } else {
            while index < line.len() && bytes[index] != b' ' && bytes[index] != b'\t' {
                // ASCII delimiters cannot occur inside a UTF-8 code point.
                index += 1;
            }
        }
        let token = &line[token_start..index];
        if !is_space
            && col > 0
            && if PRINTABLE { token.len() > max_width - col } else { !token_fits(token, col, max_width) }
        {
            row += 1;
            col = 0;
        }
        if PRINTABLE {
            // A full final row still belongs to this token. A wrap at its end is decided by the next cell.
            if target < index {
                return row + ((col + target - token_start) / max_width) as u32;
            }
            let total = col + token.len();
            if total <= max_width {
                col = total;
            } else {
                row += ((total - 1) / max_width) as u32;
                col = (total - 1) % max_width + 1;
            }
            continue;
        }
        for (rel, ch) in token.char_indices() {
            let at = token_start + rel;
            let w = char_width(ch);
            if col > 0 && col + w > max_width {
                row += 1;
                col = 0;
            }
            if at >= target {
                return row;
            }
            col += w;
        }
        if target < index {
            return row;
        }
    }
    row
}

// Once a token exceeds the remaining width, its total width cannot affect this break.
fn token_fits(token: &str, col: usize, max_width: usize) -> bool {
    let Some(mut remaining) = max_width.checked_sub(col) else { return false };
    for ch in token.chars() {
        let Some(next) = remaining.checked_sub(char_width(ch)) else {
            return false;
        };
        remaining = next;
    }
    true
}

fn char_width(ch: char) -> usize {
    if ch == '\t' { 4 } else { ch.width().unwrap_or(0) }
}

#[cfg(test)]
mod tests {
    use opencode_store::MessageKey;
    use opencode_ui::theme::{Catalog, ThemeMode};
    use opentui::style::Style;
    use serde_json::json;

    use super::*;

    fn messages(value: serde_json::Value) -> Vec<SessionMessageInfo> {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn match_presence_agrees_with_highlight_ranges() {
        for query in ["needle", "k", ".", "ß", "a+b", "☕", "é"] {
            let pattern = find_pattern(query).unwrap();
            for text in ["", "Needle and needle", "K k", "a.b", "Straße", "a+b", "café", "☕\r\n"] {
                assert_eq!(pattern.is_match(text), !find_ranges(text, Some(&pattern)).is_empty());
            }
        }
    }

    #[test]
    fn dense_single_byte_counts_match_unicode_regex_at_block_boundaries() {
        for key in ["a", "E", "k", "s", "0", ".", "ab", "K"] {
            let pattern = find_pattern(key).unwrap();
            let dense = "all East K sk 0. aE Sks k 01. ".repeat(600);
            let sparse = format!("z Z z Z {}z Z", " ".repeat(32_800));
            let mixed = "aE sk 0. K S aE ".repeat(768);
            for text in [dense, sparse] {
                assert_eq!(pattern.count(&text), pattern.regex.find_iter(&text).count());
            }
            for at in [127, 128, 511, 512, 4094, 4095, 4096, 8191, 8192] {
                let text = format!("{}Kſé🙂{}", &mixed[..at], &mixed[at..]);
                assert_eq!(pattern.count(&text), pattern.regex.find_iter(&text).count());
            }
        }
    }

    #[test]
    fn lines_that_fit_keep_one_row_but_tabs_can_still_wrap() {
        let text = "alpha.\nabc\tZ\nneedle";
        assert_eq!(wrapped_row(text, text.find('.').unwrap(), 7), 0);
        assert_eq!(wrapped_row(text, text.find('Z').unwrap(), 7), 2);
        assert_eq!(wrapped_row(text, text.find("needle").unwrap(), 7), 3);
        assert_eq!(wrapped_row("zero\x00columns", 5, 12), 0);
    }

    #[test]
    fn matches_plain_text_without_case_ignoring_surrounding_whitespace() {
        assert!(find_pattern("   ").is_none());
        assert_eq!(
            find_ranges("Needle, needle, NEEDLE", find_pattern(" needle ").as_ref()),
            vec![FindRange { start: 0, end: 6 }, FindRange { start: 8, end: 14 }, FindRange { start: 16, end: 22 },]
        );
        assert_eq!(find_ranges("a.b axb (x)", find_pattern("a.b").as_ref()), vec![FindRange { start: 0, end: 3 }]);
        assert_eq!(find_ranges("call (x) now", find_pattern("(x)").as_ref()), vec![FindRange { start: 5, end: 8 }]);
        assert_eq!(
            find_ranges("aaaa", find_pattern("aa").as_ref()),
            vec![FindRange { start: 0, end: 2 }, FindRange { start: 2, end: 4 }]
        );
        assert_eq!(find_pattern("Needle"), find_pattern("needle"));
        assert_eq!(find_pattern("  Needle  "), find_pattern("needle"));
        let dotted = find_pattern("İstanbul").unwrap();
        assert_eq!(find_ranges("İstanbul", Some(&dotted)), vec![FindRange { start: 0, end: "İstanbul".len() }]);
    }

    #[test]
    fn text_cursor_handles_skipped_repeated_and_out_of_order_ordinals() {
        let list = messages(json!([{
            "id": "a1", "type": "assistant", "agent": "build",
            "model": { "providerID": "p", "id": "m" }, "time": { "created": 1 },
            "content": [
                { "type": "text", "text": "one" },
                { "type": "reasoning", "text": "hidden" },
                { "type": "text", "text": " " },
                { "type": "text", "text": "three" }
            ]
        }]));
        let specs = [0, 2, 2, 1, 9, 2, 0].map(|n| Spec::Part { message: MessageKey(0), part: Part::Text(n) });
        let parts = find_parts(&specs, Messages::of(&list));
        let texts: Vec<_> = parts.iter().map(|part| part.text.as_str()).collect();
        assert_eq!(texts, ["one", "three", "three", "three", "one"]);
    }

    #[test]
    fn searches_prompts_assistant_text_and_compaction_summaries_in_transcript_order() {
        let list = messages(json!([
            { "id": "u1", "type": "user", "text": "find the needle", "time": { "created": 1 } },
            {
                "id": "c1",
                "type": "compaction",
                "status": "completed",
                "reason": "manual",
                "summary": " a needle summary ",
                "time": { "created": 2 }
            },
            {
                "id": "c2",
                "type": "compaction",
                "status": "failed",
                "reason": "manual",
                "error": { "type": "aborted", "message": "needle cancelled" },
                "time": { "created": 3 }
            },
            {
                "id": "c3",
                "type": "compaction",
                "status": "failed",
                "reason": "manual",
                "error": { "type": "provider", "message": " needle failed " },
                "time": { "created": 4 }
            },
            {
                "id": "a1",
                "type": "assistant",
                "agent": "build",
                "model": { "providerID": "p", "id": "m" },
                "time": { "created": 5 },
                "content": [
                    { "type": "reasoning", "text": "needle in my thoughts" },
                    { "type": "text", "text": "  first needle  " },
                    { "type": "tool", "id": "tool-1", "name": "grep", "state": { "status": "completed", "input": { "pattern": "needle" }, "content": [] }, "time": { "created": 5 } },
                    { "type": "text", "text": "second needle" }
                ]
            }
        ]));
        let specs = vec![
            Spec::Message(MessageKey(0)),
            Spec::Message(MessageKey(1)),
            Spec::Message(MessageKey(2)),
            Spec::Message(MessageKey(3)),
            Spec::Part { message: MessageKey(4), part: Part::Reasoning(0) },
            Spec::Part { message: MessageKey(4), part: Part::Text(0) },
            Spec::Part { message: MessageKey(4), part: Part::Tool(2) },
            Spec::Part { message: MessageKey(4), part: Part::Text(1) },
        ];
        let parts = find_parts(&specs, Messages::of(&list));
        assert_eq!(
            parts,
            vec![
                FindPart { key: FindPartKey::message("u1"), text: "find the needle".into(), markdown: false },
                FindPart { key: FindPartKey::message("c1"), text: "a needle summary".into(), markdown: true },
                FindPart { key: FindPartKey::message("c3"), text: "needle failed".into(), markdown: true },
                FindPart { key: FindPartKey::text("a1", 0), text: "first needle".into(), markdown: true },
                FindPart { key: FindPartKey::text("a1", 1), text: "second needle".into(), markdown: true },
            ]
        );
        let matches = find_matches(&parts, find_pattern("needle").as_ref(), |part, pattern| {
            find_ranges(&part.text, Some(pattern)).len()
        });
        assert_eq!(matches.total(), 5);
        assert_eq!(
            (0..5).map(|index| matches.get(index).unwrap().key).collect::<Vec<_>>(),
            vec![
                FindPartKey::message("u1"),
                FindPartKey::message("c1"),
                FindPartKey::message("c3"),
                FindPartKey::text("a1", 0),
                FindPartKey::text("a1", 1),
            ]
        );
    }

    #[test]
    fn paints_ranges_across_span_boundaries() {
        let theme = Catalog::default().load("opencode", ThemeMode::Dark).unwrap().theme;
        let spans = vec![Span::raw("Hello "), Span::styled("world", Style::new().bold())];
        let painted = paint_spans(spans, &[FindRange { start: 4, end: 8 }], 0, None, &theme);
        let summary: Vec<(&str, bool, bool)> = painted
            .iter()
            .map(|span| {
                (
                    span.content.as_ref(),
                    span.style.bg == Some(theme.find.background.r#match),
                    span.style.attributes.contains(opentui::style::Attributes::BOLD),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![("Hell", false, false), ("o ", true, false), ("wo", true, true), ("rld", false, true)]
        );

        let current = paint_spans(
            vec![Span::raw("Hello "), Span::raw("world")],
            &[FindRange { start: 4, end: 8 }],
            0,
            Some(0),
            &theme,
        );
        assert_eq!(current[1].style.fg, Some(theme.find.text.current));
        assert_eq!(current[1].style.bg, Some(theme.find.background.current));
    }

    #[test]
    fn paints_inline_matches_across_links_without_losing_click_targets() {
        let theme = Catalog::default().load("opencode", ThemeMode::Dark).unwrap().theme;
        let mut link = InlineSpan::from(Span::raw("βγ").link("https://example.org"));
        link.target = Some("session".to_owned());
        link.code = true;
        let spans = vec![InlineSpan::from(Span::raw("αβ")), link];
        let ranges = find_ranges("αββγ", find_pattern("ββ").as_ref());
        let painted = paint_inline_spans(spans, &ranges, 3, Some(3), &theme);
        let text: Vec<&str> = painted.iter().map(|piece| piece.span.content.as_ref()).collect();
        assert_eq!(text, ["α", "β", "β", "γ"]);
        for (index, piece) in painted.iter().enumerate() {
            assert_eq!(piece.span.style.bg, matches!(index, 1 | 2).then_some(theme.find.background.current));
            assert_eq!(piece.span.link.is_some(), index >= 2);
            assert_eq!(piece.target.as_deref(), (index >= 2).then_some("session"));
            assert_eq!(piece.code, index >= 2);
        }
    }

    #[test]
    fn locates_matches_in_wide_first_words_without_laying_out_the_suffix() {
        let word = "a".repeat(4096);
        let text = format!("before\n{word}終 here");
        assert_eq!(wrapped_row(&text, 7, 64), 1);
        assert_eq!(wrapped_row(&text, 7 + 63, 64), 1);
        assert_eq!(wrapped_row(&text, 7 + 64, 64), 2);
        assert_eq!(wrapped_row(&text, 7 + 3333, 64), 53);
        assert_eq!(wrapped_row(&word, word.len(), 64), 63);
        assert_eq!(wrapped_row(&text, 7 + word.len() + 1, 64), 65);

        let continued = format!("tag {}끝", "a".repeat(4096));
        assert_eq!(wrapped_row(&continued, 4, 64), 1);
        assert_eq!(wrapped_row(&continued, 4 + 1024, 64), 17);
    }

    #[test]
    fn long_printable_wrap_keeps_word_and_exact_width_boundaries() {
        let body = "alpha beta  gamma; ".repeat(13) + &"x".repeat(173);
        let mixed = [body.clone(), body.clone() + "終", body.clone() + " tabs\tand 🧪", body + "  "];
        for line in &mixed {
            for target in 120..=line.len() {
                for width in [1, 2, 7, 19, 31, 80, 233, 512] {
                    assert_eq!(
                        wrapped_line_row(line, target, width),
                        wrapped_line_row_impl::<false>(line, target, width),
                        "target={target}, width={width}, line={line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn finds_the_wrapped_row_that_shows_an_offset() {
        let text = "alpha beta gamma\nsecond";
        assert_eq!(wrapped_row(text, text.find("beta").unwrap(), 11), 0);
        assert_eq!(wrapped_row(text, text.find("gamma").unwrap(), 11), 1);
        assert_eq!(wrapped_row(text, text.find("second").unwrap(), 11), 2);
    }

    #[test]
    fn dense_plain_prompt_paint_matches_the_original_pieces_and_locator() {
        let theme = Catalog::default().load("opencode", ThemeMode::Dark).unwrap().theme;
        let cases = [
            "a".repeat(65_536),
            "Aa".repeat(32_768),
            "aAb c
".repeat(12_000),
            "noise aaA middle a
".repeat(4_000),
            "111 gap 1".repeat(8_000),
        ];
        for source in &cases {
            let query = if source.starts_with('1') { "1" } else { "a" };
            let pattern = find_pattern(query).unwrap();
            let ranges = find_ranges(source, Some(&pattern));
            for current in [None, Some(0), Some(1), Some(ranges.len() / 2), Some(ranges.len()), Some(usize::MAX)] {
                let (painted, offset) = paint_dense_user_find(source, &pattern, current, &theme).unwrap();
                let old = paint_spans(vec![Span::raw(source.as_str())], &ranges, 0, current, &theme);
                assert_eq!(offset, current.and_then(|index| ranges.get(index)).map(|range| range.start));
                assert_eq!(painted.len(), old.len());
                assert_eq!(painted.capacity(), painted.len());
                for (new, old) in painted.iter().zip(&old) {
                    assert_eq!(new.content, old.content);
                    assert_eq!(new.style, old.style);
                    assert_eq!(new.link, old.link);
                }
            }
        }

        let pattern = find_pattern("a").unwrap();
        for source in [
            "Aa".repeat(100),
            "a©".repeat(35_000),
            "a".repeat(65_536) + " http",
            "a".repeat(65_536) + " https://example.org",
            "x".repeat(100_000) + "a",
            "a".repeat(4096) + &"x".repeat(100_000),
        ] {
            assert!(paint_dense_user_find(&source, &pattern, None, &theme).is_none());
        }
    }

    #[test]
    fn paint_dense_single_span_preserves_pieces_and_link_styles() {
        let theme = Catalog::default().load("opencode", ThemeMode::Dark).unwrap().theme;
        let source = format!("{} αα", "α".repeat(20));
        let url = "https://example.test/";
        let ranges = find_ranges(&source, find_pattern("α").as_ref());
        let spans = paint_spans(vec![Span::raw(source.as_str()).link(url)], &ranges, 5, Some(25), &theme);
        assert_eq!(spans.iter().map(|s| s.content.as_ref()).collect::<String>(), source);
        assert_eq!(spans.len(), 23);
        assert_eq!(spans.capacity(), spans.len());
        assert!(spans.iter().all(|span| span.link.as_deref() == Some(url)));
        assert_eq!(spans[20].style.bg, None);
        assert_eq!(spans[21].style.bg, Some(theme.find.background.current));
    }

    #[test]
    fn owned_near_tail_match_keeps_the_prefix_allocation() {
        let theme = Catalog::default().load("opencode", ThemeMode::Dark).unwrap().theme;
        let url = "https://example.test/reference";
        let head = "猫".repeat(24_000);
        let mut source = String::with_capacity(head.len() + "βneedle終".len());
        source.push_str(&head);
        source.push_str("βneedle終");
        let allocation = source.as_ptr();
        let end = head.len() + "βneedle".len();
        let mut span = Span::raw("").link(url);
        span.content = Cow::Owned(source);
        let spans = paint_spans(vec![span], &[FindRange { start: head.len(), end }], 4, Some(4), &theme);
        let [prefix, hit, suffix] = spans.as_slice() else { panic!("expected three pieces") };
        assert_eq!(prefix.content, head.as_str());
        assert_eq!(prefix.content.as_ptr(), allocation);
        assert_eq!(hit.content, "βneedle");
        assert_eq!(hit.style.fg, Some(theme.find.text.current));
        assert_eq!(hit.style.bg, Some(theme.find.background.current));
        assert_eq!(prefix.style.bg, None);
        assert_eq!(suffix.content, "終");
        assert_eq!(suffix.style.bg, None);
        assert!(spans.iter().all(|s| s.link.as_deref() == Some(url)));
    }

    #[test]
    fn borrowed_find_spans_keep_ranges_and_link_metadata_without_copying_the_text() {
        let theme =
            opencode_ui::theme::Catalog::default().load("opencode", opencode_ui::theme::ThemeMode::Dark).unwrap().theme;
        let source = String::from("αβ middle 🧭");
        let url = "https://example.test/reference";
        let start = source.find("middle").unwrap();
        let spans = paint_spans(
            vec![Span::raw(source.as_str()).link(url)],
            &[FindRange { start, end: start + "middle".len() }],
            0,
            Some(0),
            &theme,
        );
        let [before, found, after] = spans.as_slice() else { panic!("expected a split around the match") };
        assert_eq!(found.style.bg, Some(theme.find.background.current));
        for (span, text) in [before, found, after].into_iter().zip(["αβ ", "middle", " 🧭"]) {
            assert!(matches!(&span.content, Cow::Borrowed(actual) if *actual == text));
            assert_eq!(span.link.as_deref(), Some(url));
        }
    }
}
