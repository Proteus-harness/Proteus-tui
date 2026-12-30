//! Fuzzy matching and ranking for the select dialog. Preserve tie order as well as scores.

mod accents;

use opencode_api_types::js::is_whitespace;
use std::borrow::{Borrow, Cow};
use std::collections::HashMap;

const NEG: f64 = f64::NEG_INFINITY;

struct Search {
    lower: Vec<u16>,
    bitflags: u32,
    contains_space: bool,
    spaces: Vec<Vec<u16>>,
}

struct Prepared {
    lower: Vec<u16>,
    bitflags: u32,
    next: Boundaries,
    /// Number of runs in `next`, before a word search inserts extra boundaries.
    beginnings: usize,
}

/// Prepared target strings kept across searches, as fuzzysort keeps `prepare`d targets, so a list searched on
/// every keystroke prepares each string once. Keyed by the text, since callers may build their targets again for
/// each search; strings that the last search did not see are dropped.
#[derive(Default)]
pub struct Cache {
    prepared: HashMap<String, (Prepared, u64)>,
    pass: u64,
}

/// The search strings of a list's targets, prepared once, for a list searched on every keystroke whose targets stay
/// the same between keystrokes. Search it with [`go_prepared`].
pub struct Targets<const N: usize> {
    /// Each distinct string once: targets often share one, such as a category.
    strings: Vec<Prepared>,
    /// Each target's keys, in target order, as indexes into `strings`.
    keys: Vec<[Option<u32>; N]>,
}

impl<const N: usize> Targets<N> {
    pub fn new<T>(targets: &[T], keys: impl Fn(&T) -> [Option<&str>; N]) -> Self {
        let mut seen: HashMap<&str, u32> = HashMap::new();
        let mut strings = Vec::new();
        let keys = targets
            .iter()
            .map(|target| {
                searchable(keys(target)).map(|key| {
                    key.map(|key| {
                        *seen.entry(key).or_insert_with(|| {
                            strings.push(prepare(key));
                            u32::try_from(strings.len() - 1).expect("fewer than 2^32 search strings")
                        })
                    })
                })
            })
            .collect();
        Self { strings, keys }
    }

    fn prepared(&self) -> impl Iterator<Item = [Option<&Prepared>; N]> {
        self.keys.iter().map(|keys| keys.map(|key| key.map(|key| &self.strings[key as usize])))
    }
}

/// Returns the indexes of the matching targets, best first. `keys` gives each target's searchable strings,
/// and `score` combines their normalized scores.
pub fn go<T, const N: usize>(
    search: &str,
    targets: &[T],
    keys: impl Fn(&T) -> [Option<&str>; N],
    score: impl Fn(&[f64; N]) -> f64,
    threshold: f64,
) -> Vec<usize> {
    let prepared = targets.iter().map(|target| searchable(keys(target)).map(|key| key.map(prepare)));
    scan(search, prepared, |keys, _, _| score(keys), threshold, usize::MAX)
}

/// [`go`] with the targets' strings prepared once in `cache`.
pub fn go_cached<T, const N: usize>(
    cache: &mut Cache,
    search: &str,
    targets: &[T],
    keys: impl Fn(&T) -> [Option<&str>; N],
    score: impl Fn(&[f64; N]) -> f64,
    threshold: f64,
) -> Vec<usize> {
    if search.is_empty() {
        return Vec::new();
    }
    for key in targets.iter().flat_map(|target| searchable(keys(target))).flatten() {
        match cache.prepared.get_mut(key) {
            Some(entry) => entry.1 = cache.pass,
            None => {
                cache.prepared.insert(key.to_owned(), (prepare(key), cache.pass));
            }
        }
    }
    let prepared = &cache.prepared;
    let lookup = targets.iter().map(|target| searchable(keys(target)).map(|key| key.map(|key| &prepared[key].0)));
    let out = scan(search, lookup, |keys, _, _| score(keys), threshold, usize::MAX);
    let pass = cache.pass;
    cache.prepared.retain(|_, entry| entry.1 == pass);
    cache.pass += 1;
    out
}

/// [`go`] whose `score` also gets fuzzysort's own normalized score for the target, the `objResults.score` a
/// TS `scoreFn` reads (the best key, with a bonus for matching several), and the target's index. At most
/// `limit` results are kept, as fuzzysort's `limit` keeps them, ties included.
pub fn go_scored<T, const N: usize>(
    search: &str,
    targets: &[T],
    keys: impl Fn(&T) -> [Option<&str>; N],
    score: impl Fn(&[f64; N], f64, usize) -> f64,
    threshold: f64,
    limit: usize,
) -> Vec<usize> {
    let prepared = targets.iter().map(|target| searchable(keys(target)).map(|key| key.map(prepare)));
    scan(search, prepared, score, threshold, limit)
}

/// [`go_scored`] over targets prepared once.
pub fn go_prepared<const N: usize>(
    search: &str,
    targets: &Targets<N>,
    score: impl Fn(&[f64; N], f64, usize) -> f64,
    threshold: f64,
    limit: usize,
) -> Vec<usize> {
    scan(search, targets.prepared(), score, threshold, limit)
}

/// The same match admission as [`go_prepared`], in input order. Use this when the caller owns the ranking.
pub fn matching_prepared<const N: usize>(
    search: &str,
    targets: &Targets<N>,
    score: impl Fn(&[f64; N], f64, usize) -> f64,
) -> Vec<usize> {
    let mut matches = Vec::new();
    for_each_match(search, targets.prepared(), score, 0.0, |index, _| matches.push(index));
    matches
}

/// The keys a search reads: empty strings match nothing.
fn searchable<const N: usize>(keys: [Option<&str>; N]) -> [Option<&str>; N] {
    keys.map(|key| key.filter(|key| !key.is_empty()))
}

/// Buffers one search reuses for every target.
#[derive(Default)]
struct Scratch {
    matched: Match,
    /// Only the extra word starts for the current target, in ascending order.
    moved: Vec<usize>,
}

/// The working positions of [`single`], and in `best` the match it scored.
#[derive(Default)]
struct Match {
    simple: Vec<usize>,
    strict: Vec<usize>,
    best: Vec<usize>,
}

fn scan<P: Borrow<Prepared>, const N: usize>(
    search: &str,
    targets: impl Iterator<Item = [Option<P>; N]>,
    score: impl Fn(&[f64; N], f64, usize) -> f64,
    threshold: f64,
    limit: usize,
) -> Vec<usize> {
    let mut heap = Vec::new();
    for_each_match(search, targets, score, threshold, |index, total| {
        if heap.len() < limit {
            let leaf = heap.len();
            heap.push((total, index));
            sift(&mut heap, leaf);
        } else if total > heap[0].0 {
            heap[0] = (total, index);
            sift(&mut heap, 0);
        }
    });
    let mut out = vec![0; heap.len()];
    for slot in out.iter_mut().rev() {
        *slot = heap.swap_remove(0).1;
        if !heap.is_empty() {
            sift(&mut heap, 0);
        }
    }
    out
}

fn for_each_match<P: Borrow<Prepared>, const N: usize>(
    search: &str,
    targets: impl Iterator<Item = [Option<P>; N]>,
    score: impl Fn(&[f64; N], f64, usize) -> f64,
    threshold: f64,
    mut found: impl FnMut(usize, f64),
) {
    if search.is_empty() {
        return;
    }
    let search = prepare_search(search);
    let threshold = denormalize(threshold);
    let mut partial = vec![NEG; search.spaces.len()];
    let mut best = vec![NEG; search.spaces.len()];
    let mut scratch = Scratch::default();
    'outer: for (index, prepared) in targets.enumerate() {
        let prepared = prepared.each_ref().map(|key| key.as_ref().map(Borrow::borrow));
        let bitflags = prepared.iter().flatten().fold(0, |flags, key| flags | key.bitflags);
        if search.bitflags & bitflags != search.bitflags {
            continue;
        }
        best.fill(NEG);
        let mut results = [NEG; N];
        for (key, target) in prepared.iter().enumerate() {
            let Some(target) = *target else { continue };
            let Some(result) = algorithm(&search, target, &mut partial, &mut scratch) else {
                continue;
            };
            results[key] = result;
            if search.contains_space {
                for i in 0..search.spaces.len() {
                    if partial[i] > -1000.0 && best[i] > NEG {
                        let tmp = (best[i] + partial[i]) / 4.0;
                        if tmp > best[i] {
                            best[i] = tmp;
                        }
                    }
                    if partial[i] > best[i] {
                        best[i] = partial[i];
                    }
                }
            }
        }
        if search.contains_space {
            if best.contains(&NEG) {
                continue 'outer;
            }
        } else if results.iter().all(|score| *score == NEG) {
            continue;
        }
        let combined = if search.contains_space {
            best.iter().sum()
        } else {
            results.iter().fold(NEG, |combined, &result| {
                let bonus = if result > -1000.0 && combined > NEG {
                    ((combined + result) / 4.0).max(combined)
                } else {
                    combined
                };
                bonus.max(result)
            })
        };
        let normalized = results.map(normalize);
        let total = score(&normalized, normalize(combined), index);
        if total == 0.0 || total.is_nan() {
            continue;
        }
        let total = denormalize(total);
        if total < threshold {
            continue;
        }
        found(index, total);
    }
}

fn normalize(score: f64) -> f64 {
    if score == NEG {
        return 0.0;
    }
    if score > 1.0 {
        return score;
    }
    std::f64::consts::E.powf(((-score + 1.0).powf(0.04307) - 1.0) * -2.0)
}

fn denormalize(score: f64) -> f64 {
    if score == 0.0 {
        return NEG;
    }
    if score > 1.0 {
        return score;
    }
    1.0 - (score.ln() / -2.0 + 1.0).powf(1.0 / 0.04307)
}

fn lowercase(folded: &str) -> Vec<u16> {
    folded.to_lowercase().encode_utf16().collect()
}

fn lower_info(folded: &str) -> (Vec<u16>, u32, bool) {
    let lower = lowercase(folded);
    let mut bitflags = 0u32;
    let mut space = false;
    for &code in &lower {
        space |= code == 32;
        bitflags |= flag(code);
    }
    (lower, bitflags, space)
}

fn flag(code: u16) -> u32 {
    let bit = match code {
        32 => return 0,
        97..=122 => code - 97,
        48..=57 => 26,
        0..=127 => 30,
        _ => 31,
    };
    1 << bit
}

fn prepare_search(search: &str) -> Search {
    let search = search.trim_matches(is_whitespace);
    let (lower, bitflags, contains_space) = lower_info(&remove_accents(search));
    let mut spaces = Vec::new();
    if contains_space {
        let mut seen: Vec<&str> = Vec::new();
        for word in search.split(is_whitespace) {
            if word.is_empty() || seen.contains(&word) {
                continue;
            }
            seen.push(word);
            spaces.push(lowercase(&remove_accents(word)));
        }
    }
    Search { lower, bitflags, contains_space, spaces }
}

fn prepare(target: &str) -> Prepared {
    let folded = match remove_accents(target) {
        // A borrowed result is ASCII. Paths and command names need no intermediate lowercase String or UTF-16 pass.
        Cow::Borrowed(ascii) => return prepare_ascii(ascii),
        Cow::Owned(folded) => folded,
    };
    prepare_folded(&folded)
}

// Large prompts are searched in the queued-prompts picker. Their boundary positions
// need only four bytes while they fit in u32; keep ordinary names and the unbounded
// wide fallback on the existing usize implementation.
const COMPACT_MIN: usize = 128 * 1024;

fn compact_positions(bytes: usize) -> bool {
    bytes >= COMPACT_MIN && u32::try_from(bytes).is_ok()
}

#[derive(Debug, PartialEq, Eq)]
enum Boundaries {
    Wide(Box<[usize]>),
    Compact(Box<[u32]>),
}

trait Boundary: Copy {
    fn from_index(index: usize) -> Self;
    fn index(self) -> usize;
    fn store(next: Vec<Self>) -> Boundaries;
}

impl Boundary for usize {
    fn from_index(index: usize) -> Self {
        index
    }
    fn index(self) -> usize {
        self
    }
    fn store(next: Vec<Self>) -> Boundaries {
        Boundaries::Wide(next.into_boxed_slice())
    }
}

impl Boundary for u32 {
    fn from_index(index: usize) -> Self {
        // Both ASCII and UTF-16 positions fit within the checked input byte length.
        index as u32
    }
    fn index(self) -> usize {
        self as usize
    }
    fn store(next: Vec<Self>) -> Boundaries {
        Boundaries::Compact(next.into_boxed_slice())
    }
}

fn prepare_ascii(target: &str) -> Prepared {
    if compact_positions(target.len()) {
        prepare_ascii_compact(target)
    } else {
        prepare_ascii_with::<usize>(target)
    }
}

#[inline(never)]
fn prepare_ascii_compact(target: &str) -> Prepared {
    prepare_ascii_with::<u32>(target)
}

fn prepare_ascii_with<B: Boundary>(target: &str) -> Prepared {
    let mut lower = Vec::with_capacity(target.len());
    let mut bitflags = 0;
    let mut next = Beginnings::<B>::new(target.len());
    for (index, byte) in target.bytes().enumerate() {
        let code = u16::from(byte.to_ascii_lowercase());
        lower.push(code);
        bitflags |= flag(code);
        next.add(index, u16::from(byte));
    }
    let (next, beginnings) = next.finish(target.len());
    Prepared { lower, bitflags, next: B::store(next), beginnings }
}

fn prepare_folded(folded: &str) -> Prepared {
    if compact_positions(folded.len()) {
        prepare_folded_compact(folded)
    } else {
        prepare_folded_with::<usize>(folded)
    }
}

#[inline(never)]
fn prepare_folded_compact(folded: &str) -> Prepared {
    prepare_folded_with::<u32>(folded)
}

fn prepare_folded_with<B: Boundary>(folded: &str) -> Prepared {
    let (lower, bitflags, _) = lower_info(folded);
    let mut next = Beginnings::<B>::new(lower.len());
    let mut len = 0;
    for (i, code) in folded.encode_utf16().enumerate() {
        next.add(i, code);
        len = i + 1;
    }
    let (next, beginnings) = next.finish(len);
    Prepared { lower, bitflags, next: B::store(next), beginnings }
}

/// Beginnings use UTF-16 positions before lowercasing. Each new boundary ends the previous run.
struct Beginnings<B> {
    next: Vec<B>,
    runs: usize,
    was_upper: bool,
    was_alnum: bool,
}

impl<B: Boundary> Beginnings<B> {
    fn new(capacity: usize) -> Self {
        Self { next: Vec::with_capacity(capacity), runs: 0, was_upper: false, was_alnum: false }
    }

    fn add(&mut self, index: usize, code: u16) {
        let upper = (65..=90).contains(&code);
        let alnum = upper || (97..=122).contains(&code) || (48..=57).contains(&code);
        if upper && !self.was_upper || !self.was_alnum || !alnum {
            self.runs += usize::from(index != 0);
            self.next.resize(index, B::from_index(index));
        }
        self.was_upper = upper;
        self.was_alnum = alnum;
    }

    fn finish(mut self, len: usize) -> (Vec<B>, usize) {
        self.next.resize(len, B::from_index(len));
        (self.next, self.runs + usize::from(len != 0))
    }
}

/// `remove_accents`: Latin letters decomposed, and the marks U+0300 to U+036F dropped.
fn remove_accents(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return text.into();
    }
    let folded = text.chars().fold(String::with_capacity(text.len()), |mut out, char| {
        match accents::FOLD.binary_search_by_key(&char, |(from, _)| *from) {
            Ok(index) => out.push_str(accents::FOLD[index].1),
            Err(_) => out.push(char),
        }
        out
    });
    folded.into()
}

fn find(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(haystack.len()));
    }
    (from..haystack.len().saturating_sub(needle.len() - 1)).find(|&i| haystack[i..].starts_with(needle))
}

fn next_beginning<B: Boundary>(original: &[B], moved: &[usize], index: usize) -> usize {
    let original = original[index].index();
    let extra = match moved {
        [] => None,
        [only] => (*only > index).then_some(*only),
        several => several.get(several.partition_point(|&at| at <= index)).copied(),
    };
    extra.map_or(original, |at| original.min(at))
}

fn move_beginning<B: Boundary>(original: &[B], moved: &mut Vec<usize>, beginning: usize) {
    if original[beginning - 1].index() != beginning
        && let Err(at) = moved.binary_search(&beginning)
    {
        moved.insert(at, beginning);
    }
}

// `algorithm`: the score of one search against one target, or `None`. Leaves the match indexes in `matched.best`.
fn single(search: &[u16], target: &Prepared, moved: &[usize], matched: &mut Match) -> Option<f64> {
    match &target.next {
        Boundaries::Wide(next) => single_with(search, target, next, moved, matched),
        Boundaries::Compact(next) => single_with(search, target, next, moved, matched),
    }
}

#[inline(never)]
fn single_with<B: Boundary>(
    search: &[u16],
    target: &Prepared,
    original: &[B],
    moved: &[usize],
    matched: &mut Match,
) -> Option<f64> {
    let codes = &target.lower;
    let next_len = original.len();
    let next = |index| next_beginning(original, moved, index);
    let search_len = search.len();
    let target_len = codes.len();
    if search_len == 0 || target_len == 0 {
        return None;
    }
    let Match { simple, strict, best } = matched;
    simple.clear();
    strict.clear();
    let (mut search_i, mut target_i) = (0, 0);
    loop {
        if search[search_i] == codes[target_i] {
            simple.push(target_i);
            search_i += 1;
            if search_i == search_len {
                break;
            }
        }
        target_i += 1;
        if target_i >= target_len {
            return None;
        }
    }
    let mut success = false;
    search_i = 0;
    target_i = if simple[0] == 0 { 0 } else { next(simple[0] - 1) };
    let mut backtracks = 0;
    if target_i != target_len {
        loop {
            if target_i >= target_len {
                if search_i == 0 {
                    break;
                }
                backtracks += 1;
                if backtracks > 200 {
                    break;
                }
                search_i -= 1;
                let last = strict.pop().expect("a match to undo");
                target_i = next(last);
            } else if search[search_i] == codes[target_i] {
                strict.push(target_i);
                search_i += 1;
                if search_i == search_len {
                    success = true;
                    break;
                }
                target_i += 1;
            } else {
                target_i = next(target_i);
            }
        }
    }
    let mut substring = if search_len <= 1 { None } else { find(codes, search, simple[0]) };
    let mut substring_beginning = substring.is_some_and(|i| i == 0 || next(i - 1) == i);
    if let Some(found) = substring.filter(|_| !substring_beginning) {
        let mut i = 0;
        while i < next_len {
            if i > found && (0..search_len).all(|s| codes.get(i + s) == Some(&search[s])) {
                substring = Some(i);
                substring_beginning = true;
                break;
            }
            i = next(i);
        }
    }
    let is_substring = substring.is_some();
    let score_of = |matches: &[usize]| -> f64 {
        let mut score = 0.0;
        let mut groups = 0.0;
        for i in 1..search_len {
            if matches[i] as i64 - matches[i - 1] as i64 != 1 {
                score -= matches[i] as f64;
                groups += 1.0;
            }
        }
        let unmatched = matches[search_len - 1] as f64 - matches[0] as f64 - (search_len as f64 - 1.0);
        score -= (12.0 + unmatched) * groups;
        if matches[0] != 0 {
            score -= (matches[0] * matches[0]) as f64 * 0.2;
        }
        if !success {
            score *= 1000.0;
        } else {
            let unique = if next_len == target_len {
                target.beginnings + moved.len()
            } else {
                // Beginnings use the original encoding, but matching uses lowercase positions.
                let (mut unique, mut i) = (1, next(0));
                while i < target_len {
                    unique += 1;
                    i = next(i);
                }
                unique
            };
            if unique > 24 {
                score *= (unique - 24) as f64 * 10.0;
            }
        }
        let longer = (target_len as f64 - search_len as f64) / 2.0;
        score -= longer;
        let bonus = 1.0 + (search_len * search_len) as f64;
        if is_substring {
            score /= bonus;
        }
        if substring_beginning {
            score /= bonus;
        }
        score - longer
    };
    match (success, substring) {
        (false, Some(start)) => {
            best.clear();
            best.extend(start..start + search_len);
        }
        (false, None) => std::mem::swap(best, simple),
        (true, Some(start)) if substring_beginning => {
            best.clear();
            best.extend(start..start + search_len);
        }
        (true, _) => std::mem::swap(best, strict),
    }
    Some(score_of(best.as_slice()))
}

fn algorithm(search: &Search, target: &Prepared, partial: &mut [f64], scratch: &mut Scratch) -> Option<f64> {
    if !search.contains_space {
        return single(&search.lower, target, &[], &mut scratch.matched);
    }
    // A contiguous match splits a run just after the word. The next start is the nearer of
    // the original boundary and the extra one, so there is no need to copy any original runs.
    let Scratch { matched, moved } = scratch;
    moved.clear();
    let mut score = 0.0;
    let mut first_seen = 0usize;
    let count = search.spaces.len();
    let mut any = false;
    for (i, word) in search.spaces.iter().enumerate() {
        partial[i] = NEG;
        let Some(result) = single(word, target, moved, matched) else { continue };
        any = true;
        let indexes = &matched.best;
        if i != count - 1 && indexes.windows(2).all(|pair| pair[1] - pair[0] == 1) {
            let boundary = indexes[indexes.len() - 1] + 1;
            match &target.next {
                Boundaries::Wide(next) => move_beginning(next, moved, boundary),
                Boundaries::Compact(next) => move_beginning(next, moved, boundary),
            }
        }
        score += result / count as f64;
        partial[i] = result / count as f64;
        if indexes[0] < first_seen {
            score -= (first_seen - indexes[0]) as f64 * 2.0;
        }
        first_seen = indexes[0];
    }
    if !any {
        return None;
    }
    if let Some(whole) = single(&search.lower, target, &[], matched).filter(|whole| *whole > score) {
        partial.fill(whole / count as f64);
        return Some(whole);
    }
    Some(score)
}

// Match fuzzysort's min-heap, including left-first children on ties.
// A new leaf only rises. A replaced root first sinks to a leaf, then rises by the same rule.
fn sift(heap: &mut [(f64, usize)], mut slot: usize) {
    let item = heap[slot];
    while slot < heap.len() / 2 {
        let left = slot * 2 + 1;
        let right = left + 1;
        let child = if right < heap.len() && heap[right].0 < heap[left].0 { right } else { left };
        heap[slot] = heap[child];
        slot = child;
    }
    while slot > 0 {
        let parent = (slot - 1) / 2;
        if item.0 >= heap[parent].0 {
            break;
        }
        heap[slot] = heap[parent];
        slot = parent;
    }
    heap[slot] = item;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_preparation_preserves_lowercase_flags_and_word_boundaries() {
        let check = |text: &str| {
            let Prepared { lower, bitflags, next, beginnings } = prepare(text);
            let previous = prepare_folded(text);
            assert_eq!(lower, previous.lower, "{text:?}");
            assert_eq!(bitflags, previous.bitflags, "{text:?}");
            assert_eq!(next, previous.next, "{text:?}");
            let Boundaries::Wide(next) = next else { panic!("small ASCII test uses wide positions") };
            assert_eq!(
                beginnings,
                usize::from(!next.is_empty()) + next.windows(2).filter(|run| run[0] != run[1]).count()
            );
        };
        for a in 0..128 {
            for b in 0..128 {
                check(str::from_utf8(&[a, b]).unwrap());
            }
        }
        check("");
        check("/ChangeModel command_list/ABC001.rs:99");
        check(&"SessionName_12 ".repeat(1024));
    }

    #[test]
    fn compact_boundaries_keep_exact_scores_and_positions() {
        assert!(!compact_positions(COMPACT_MIN - 1));
        assert!(compact_positions(COMPACT_MIN));
        assert!(compact_positions(u32::MAX as usize));
        if let Some(overflow) = (u32::MAX as usize).checked_add(1) {
            assert!(!compact_positions(overflow));
        }
        for target in [
            "alpha sentence a word repeatedly ".repeat(4096) + "needle red target",
            "Café İßΣ русский 中文😀 ".repeat(8192) + "needle red target",
            "Aq7_".repeat(40000) + "needle red target",
        ] {
            let folded = remove_accents(&target);
            let wide = prepare_folded_with::<usize>(&folded);
            let compact = prepare_folded_with::<u32>(&folded);
            let (Boundaries::Wide(a), Boundaries::Compact(b)) = (&wide.next, &compact.next) else {
                panic!("explicit position widths")
            };
            assert!(a.iter().copied().eq(b.iter().map(|&x| x as usize)));
            assert_eq!(wide.lower, compact.lower);
            assert_eq!(wide.bitflags, compact.bitflags);
            assert_eq!(wide.beginnings, compact.beginnings);
            for query in ["needle", "red target", "target red", "n", "aa", "café", "рус", "😀", "missing"] {
                let search = prepare_search(query);
                let mut ap = vec![NEG; search.spaces.len()];
                let mut bp = ap.clone();
                let (mut ascratch, mut bscratch) = (Scratch::default(), Scratch::default());
                assert_eq!(
                    algorithm(&search, &wide, &mut ap, &mut ascratch),
                    algorithm(&search, &compact, &mut bp, &mut bscratch),
                    "{query}"
                );
                assert_eq!(ap, bp);
                assert_eq!(ascratch.matched.best, bscratch.matched.best);
            }
        }
    }

    #[test]
    fn moved_beginnings_split_runs_without_a_copy() {
        // Includes repeat starts, original boundaries and an earlier split after a later one.
        let original: [usize; 12] = [5, 5, 5, 5, 5, 12, 12, 12, 12, 12, 12, 12];
        let mut dense = original;
        let mut moved = Vec::new();
        for beginning in [9, 3, 7, 9, 1, 4, 5, 12] {
            let replace = dense[beginning - 1];
            for at in (0..beginning).rev() {
                if dense[at] != replace {
                    break;
                }
                dense[at] = beginning;
            }
            move_beginning(&original, &mut moved, beginning);
            for (index, expected) in dense.into_iter().enumerate() {
                assert_eq!(next_beginning(&original, &moved, index), expected);
            }
            assert_eq!(2 + moved.len(), 1 + dense.windows(2).filter(|run| run[0] != run[1]).count());
        }
    }

    #[test]
    fn accents_fold_before_matching_as_remove_accents_does() {
        let score = |search: &str, target: &str| {
            let seen = std::cell::Cell::new(None);
            let keep = |_: &[f64; 1], score, _| {
                seen.set(Some(score));
                score
            };
            go_scored(search, &[target], |target| [Some(*target)], keep, 0.0, 1);
            seen.get()
        };
        // An accented letter, a decomposed one, and an accented search score as their plain forms.
        for (search, target, plain) in [
            ("cafe", "Café crème", "Cafe creme"),
            ("ang", "Ångström", "Angstrom"),
            ("cafe", "Cafe\u{301}", "Cafe"),
            ("crème", "cream creme", "cream creme"),
        ] {
            assert_eq!(score(search, target), score(search, plain), "{search:?} in {target:?}");
            assert!(score(search, target).is_some(), "{search:?} in {target:?}");
        }
        // Letters without a decomposition and other scripts stay.
        assert_eq!(score("o", "Ø"), None);
        assert_eq!(score("α", "ά"), None);
        // A search of JavaScript white space only, the BOM included, is empty.
        assert_eq!(score("\u{feff} ", "\u{feff}"), None);
    }

    #[test]
    fn a_cache_finds_what_preparing_each_search_finds() {
        let targets = [
            ("Switch session", Some("session.list"), Some("Session")),
            ("New session", Some("session.new"), Some("Session")),
            ("Open editor", Some("prompt.editor"), None),
            ("Toggle sidebar", None, Some("View")),
            ("Session timeline", Some("session.timeline session timeline"), Some("Session")),
            ("Café crème", None, Some("")),
            ("", Some("ss"), None),
        ];
        type Target = (&'static str, Option<&'static str>, Option<&'static str>);
        fn keys(target: &Target) -> [Option<&str>; 3] {
            [Some(target.0), target.1, target.2]
        }
        let score = |scores: &[f64; 3]| scores[0] * 2.0 + scores[1] + scores[2];
        let mut cache = Cache::default();
        let prepared = Targets::new(&targets, keys);
        // Each search twice, so the second reads strings the first prepared, and a word search does not leave its
        // moved beginnings behind.
        for search in ["s", "ses", "session", "sess tim", "tim sess", "se se", "cafe", "x", "s", "sess tim"] {
            let plain = go(search, &targets, keys, score, 0.0);
            assert_eq!(go_cached(&mut cache, search, &targets, keys, score, 0.0), plain, "{search:?}");
            assert_eq!(go_cached(&mut cache, search, &targets, keys, score, 0.0), plain, "{search:?} again");
            assert_eq!(go_prepared(search, &prepared, |scores, _, _| score(scores), 0.0, usize::MAX), plain);
        }
        // Strings the last search did not see are dropped.
        go_cached(&mut cache, "s", &targets[..1], keys, score, 0.0);
        assert_eq!(cache.prepared.len(), 3);
    }

    #[test]
    fn unranked_prepared_matches_share_admission_with_ranked_results() {
        let rows = [
            ["GPT 6.3A", "OpenCode", "gpt-6.3-a"],
            ["Alpha Light", "Éclair AI", "alpha/light"],
            ["Alpha-light", "opencode", "provider/alpha-light"],
            ["ΑΛΦΑ / 小模型", "Other", "alpha"],
            ["Alpha-light", "opencode", "provider/alpha-light"],
        ];
        let targets = Targets::new(&rows, |row| row.map(Some));
        for query in ["", "a", "al", "light", "ALPHA light", "eclair", "αλφα", "小模型", "/alpha", "nothing"] {
            for key in [None, Some(0), Some(1), Some(2)] {
                let score = |keys: &[f64; 3], total: f64, index| {
                    if index == 2 { 0.0 } else { key.map_or(total, |key| keys[key]) }
                };
                let mut ranked = go_prepared(query, &targets, score, 0.0, usize::MAX);
                ranked.sort_unstable();
                assert_eq!(matching_prepared(query, &targets, score), ranked, "{query:?} {key:?}");
            }
        }
    }
}
