//! Prompt history, stash and frecency files have other writers that do not take our locks. Append on save, trim only
//! on load and base rewrites on the current file, never a cached copy. Keep unknown prompt fields.

use std::borrow::Cow;
use std::fs;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use opencode_util::path::Flavor;
use serde_json::{Map, Value, json};

use crate::jsonc;
use crate::lock;

pub const MAX_HISTORY_ENTRIES: usize = 50;
/// The history kept on load, in line bytes: the newest entry always stays, older ones while they fit.
pub const MAX_HISTORY_BYTES: usize = 16 << 20;
pub const MAX_STASH_ENTRIES: usize = 50;
pub const MAX_FRECENCY_ENTRIES: usize = 1000;

/// How much of a file's end [`last_line`] reads at a time.
const TAIL_CHUNK: u64 = 64 * 1024;

/// `emptyPrompt()`.
pub fn empty_prompt() -> Value {
    json!({"text": "", "files": [], "agents": [], "skills": [], "pasted": []})
}

/// `parsePromptInfo`: an object with a string `text` and an array `pasted`.
pub fn is_prompt(value: &Value) -> bool {
    value.get("text").is_some_and(Value::is_string) && value.get("pasted").is_some_and(Value::is_array)
}

/// `parsePromptInfo`: [`is_prompt`], with each server file, a `file:` uri without a local `path` or an `@` mention,
/// marked `server: ""` when it names no server, because every TUI on this machine shares these files. A `files` that
/// TypeScript's reading throws on, such as an entry without a string `uri`, drops the entry, and a `null` one goes.
pub fn parse_prompt(mut prompt: Value) -> Option<Value> {
    if !is_prompt(&prompt) {
        return None;
    }
    let map = prompt.as_object_mut()?;
    match map.get_mut("files") {
        None => {}
        // `null?.map` is `undefined`, which JSON leaves out.
        Some(Value::Null) => {
            map.shift_remove("files");
        }
        Some(Value::Array(files)) => {
            for file in files {
                if server_file(file)? {
                    let file = file.as_object_mut()?;
                    if file.get("server").is_none_or(Value::is_null) {
                        file.insert("server".into(), Value::String(String::new()));
                    }
                }
            }
        }
        Some(_) => return None,
    }
    Some(prompt)
}

/// `isServerFile`, or `None` where it throws: a file that is not an object, a `uri` that is not a string, or a
/// `mention` without a string `text`.
pub fn server_file(file: &Value) -> Option<bool> {
    let uri = file.as_object()?.get("uri")?.as_str()?;
    if !uri.starts_with("file:") || file.get("path").is_some_and(truthy) {
        return Some(false);
    }
    match file.get("mention") {
        None | Some(Value::Null) => Some(true),
        Some(mention) => Some(!mention.get("text")?.as_str()?.starts_with('@')),
    }
}

/// JavaScript truthiness.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn lines(text: &str) -> impl DoubleEndedIterator<Item = Value> + '_ {
    text.split('\n').filter(|line| !line.is_empty()).filter_map(|line| serde_json::from_str(line).ok())
}

/// The last line of `file` that parses and that `keep` accepts, as [`lines`] would find it. Reads the file
/// backwards from its end in `chunk`-sized pieces, so a save reads the tail it needs, not every entry the
/// file has gained since the last load.
fn last_line<T>(file: &Path, chunk: u64, keep: impl Fn(Value) -> Option<T>) -> io::Result<Option<T>> {
    let mut file = match fs::File::open(file) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let parse = |line: &[u8]| std::str::from_utf8(line).ok().and_then(|line| serde_json::from_str(line).ok());
    let mut position = file.seek(SeekFrom::End(0))?;
    // The pieces of the line the pieces read so far began inside, the last piece first; joined once it is whole.
    let mut rest: Vec<Vec<u8>> = Vec::new();
    while position > 0 {
        let size = chunk.min(position);
        position -= size;
        let mut bytes = vec![0; size as usize];
        file.seek(SeekFrom::Start(position))?;
        file.read_exact(&mut bytes)?;
        let mut end = bytes.len();
        loop {
            let newline = bytes[..end].iter().rposition(|byte| *byte == b'\n');
            let Some(start) = newline.map(|newline| newline + 1).or((position == 0).then_some(0)) else { break };
            let found = if rest.is_empty() {
                parse(&bytes[start..end])
            } else {
                let initial = &bytes[start..end];
                let size = initial.len() + rest.iter().map(Vec::len).sum::<usize>();
                let mut line = Vec::with_capacity(size);
                line.extend_from_slice(initial);
                rest.drain(..).rev().for_each(|piece| line.extend_from_slice(&piece));
                parse(&line)
            };
            if let Some(found) = found.and_then(&keep) {
                return Ok(Some(found));
            }
            let Some(newline) = newline else { return Ok(None) };
            end = newline;
        }
        bytes.truncate(end);
        rest.push(bytes);
    }
    Ok(None)
}

fn last<T>(mut items: Vec<T>, limit: usize) -> Vec<T> {
    let excess = items.len().saturating_sub(limit);
    items.drain(..excess);
    items
}

/// Whether `text` is the encoded journal of `entries`, compared a line at a time rather than built whole.
fn holds(text: &str, entries: &[Value]) -> bool {
    let mut rest = text;
    entries.iter().all(|entry| {
        let next = rest.strip_prefix(jsonc::stringify(entry).as_str()).and_then(|rest| rest.strip_prefix('\n'));
        next.inspect(|next| rest = next).is_some()
    }) && rest.is_empty()
}

enum Journal<'a> {
    Line(Cow<'a, str>),
    Entries(Arc<Vec<Value>>),
}

/// Serialize a single retained entry once, even when healing must rewrite it.
fn healed_body(text: &str, entries: &Arc<Vec<Value>>) -> Option<Journal<'static>> {
    match entries.as_slice() {
        [] => None,
        [entry] => {
            let mut line = jsonc::stringify(entry);
            if text.strip_suffix('\n') == Some(line.as_str()) {
                return None;
            }
            line.push('\n');
            Some(Journal::Line(Cow::Owned(line)))
        }
        _ => (!holds(text, entries)).then(|| Journal::Entries(Arc::clone(entries))),
    }
}

/// A bounded proof that serde_json emits the same compact bytes as jsonc.
fn integer_json(value: &Value, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else { return false };
    *remaining = next;
    match value {
        Value::Number(number) => {
            // Keep floats (including -0.0) on the JS canonical writer. Verify
            // integers too so the proof does not depend on serde feature unification.
            (number.as_i64().is_some() || number.as_u64().is_some())
                && serde_json::to_string(number).is_ok_and(|text| text == jsonc::stringify(value))
        }
        Value::Array(values) => values.iter().all(|value| integer_json(value, remaining)),
        Value::Object(values) => values.values().all(|value| integer_json(value, remaining)),
        _ => true,
    }
}

/// Compare serialized chunks directly; a mismatch is local to this proof.
struct MatchBytes<'a>(&'a [u8]);

impl Write for MatchBytes<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.strip_prefix(bytes).ok_or(io::ErrorKind::InvalidData)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A canonical final large record already lives in the exact read snapshot.
/// Borrow it through the existing atomic rewrite instead of serializing a
/// second large string. Any uncertain shape or bytes use the original writer.
fn healed_view<'a>(text: Cow<'a, str>, entries: &Arc<Vec<Value>>) -> Option<Journal<'a>> {
    if let Cow::Borrowed(text) = text
        && text.len() > MAX_HISTORY_BYTES
    {
        return healed_view_wide(text, entries);
    }
    healed_body(&text, entries)
}

#[cold]
fn healed_view_wide<'a>(text: &'a str, entries: &Arc<Vec<Value>>) -> Option<Journal<'a>> {
    if let [entry] = entries.as_slice()
        && let Some(without_lf) = text.strip_suffix('\n')
    {
        let line = without_lf.rsplit_once('\n').map_or(without_lf, |(_, line)| line);
        if line.len() >= MAX_HISTORY_BYTES && integer_json(entry, &mut 256) {
            let mut matched = MatchBytes(line.as_bytes());
            if serde_json::to_writer(&mut matched, entry).is_ok() && matched.0.is_empty() {
                let start = text.len() - line.len() - 1;
                return (start != 0).then(|| Journal::Line(Cow::Borrowed(&text[start..])));
            }
        }
    }
    healed_body(text, entries)
}

fn append_text(file: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = fs::OpenOptions::new().read(true).create(true).append(true).open(file)?;
    // Keep each record independent when another writer left the last line
    // unterminated. Use the same open file for the tail check and append.
    if !text.is_empty() && !text.starts_with('\n') && file.seek(SeekFrom::End(0))? > 0 {
        file.seek(SeekFrom::Current(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            return file.write_all(format!("\n{text}").as_bytes());
        }
    }
    file.write_all(text.as_bytes())
}

/// Appends one complete JSONL record without joining it to an imported or interrupted final line.
fn append_record(file: &Path, mut record: String) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = fs::OpenOptions::new().create(true).read(true).append(true).open(file)?;
    if let Some(last) = file.metadata()?.len().checked_sub(1) {
        file.seek(SeekFrom::Start(last))?;
        let mut byte = [0];
        if file.read(&mut byte)? > 0 && byte[0] != b'\n' {
            record.insert(0, '\n');
        }
    }
    file.write_all(record.as_bytes())
}

/// `parsePromptHistory`.
/// Parses from the end, so a file grown long since the last load parses only the entries it keeps.
pub fn parse_history(text: &str) -> Vec<Value> {
    let mut bytes = 0;
    let mut entries = Vec::new();
    let mut lines = text.rsplit('\n');
    // Once the retained rows fill the budget, no further valid prompt can
    // fit. Stop before even scanning the next line, let alone decoding a
    // possibly very large JSON record. The newest prompt remains exempt.
    while bytes < MAX_HISTORY_BYTES && entries.len() < MAX_HISTORY_ENTRIES {
        let Some(line) = lines.next() else { break };
        let Some(entry) = serde_json::from_str(line).ok().and_then(parse_prompt) else { continue };
        let first = entries.is_empty();
        bytes += line.len();
        if !first && bytes > MAX_HISTORY_BYTES {
            break;
        }
        entries.push(entry);
    }
    entries.reverse();
    entries
}

/// `usePromptHistory`: the prompt history and its cursor, in memory. [`save_history`] writes an
/// entry to the file.
#[derive(Debug, Default)]
pub struct History {
    // A queued writer reads the same immutable prompt; a finished write replaces the slot by ticket.
    entries: Vec<Arc<Value>>,
    // Keep tickets only for entries with a pending write from this process, in entry order.
    tickets: Vec<Option<u64>>,
    next_ticket: u64,
    /// Whether an append already displaced the first entry of this in-memory sequence.
    trimmed: bool,
}

impl History {
    /// Loads `<state>/prompt-history.jsonl` and, under the lock, rewrites it with its valid, retained
    /// entries when that changes it.
    pub fn load(state: &Path) -> Self {
        let file = history_file(state);
        let entries = load_healed(state, &file, parse_history);
        let entries = entries.unwrap_or_else(|| parse_history(&crate::read_lossy(&file).unwrap_or_default()));
        Self {
            tickets: vec![None; entries.len()],
            entries: entries.into_iter().map(Arc::new).collect(),
            ..Self::default()
        }
    }

    pub fn entries(&self) -> &[Arc<Value>] {
        &self.entries
    }

    /// Completes the exact entry queued by the writer, not another copy of the same prompt.
    pub fn replace_tracked(&mut self, ticket: u64, next: Arc<Value>) {
        let Some(index) = self.tickets.iter().position(|known| *known == Some(ticket)) else { return };
        if index > 0 && jsonc::same(&self.entries[index - 1], &next) {
            self.entries.remove(index);
            self.tickets.remove(index);
            return;
        }
        self.entries[index] = next;
        self.tickets[index] = None;
    }

    /// `append(item)` in memory: skips a repeat of the last entry and trims to the limit.
    pub fn append(&mut self, entry: Value) -> bool {
        self.append_shared(Arc::new(entry))
    }

    /// Adds the already-shared snapshot without reserving a write ticket.
    pub fn append_shared(&mut self, entry: Arc<Value>) -> bool {
        self.push(entry, None)
    }

    /// Appends an entry with a local ticket for its asynchronous write.
    pub fn append_tracked(&mut self, entry: Arc<Value>) -> Option<u64> {
        let ticket = self.next_ticket;
        if !self.push(entry, Some(ticket)) {
            return None;
        }
        self.next_ticket += 1;
        Some(ticket)
    }

    fn push(&mut self, entry: Arc<Value>, ticket: Option<u64>) -> bool {
        if self.entries.last().is_some_and(|previous| jsonc::same(previous, &entry)) {
            return false;
        }
        self.entries.push(entry);
        self.tickets.push(ticket);
        if self.entries.len() > MAX_HISTORY_ENTRIES {
            self.trimmed = true;
            self.entries.remove(0);
            self.tickets.remove(0);
        }
        true
    }

    /// Adds the disk history before entries recorded while it was loading. A full window still needs its
    /// boundary deduplicated; only an evicted early entry proves nothing from disk can remain.
    pub fn finish_load(&mut self, mut loaded: Self) {
        if self.trimmed {
            return;
        }
        for (entry, ticket) in std::mem::take(&mut self.entries).into_iter().zip(std::mem::take(&mut self.tickets)) {
            if !loaded.push(entry, ticket)
                && ticket.is_some()
                && let Some(slot @ None) = loaded.tickets.last_mut()
            {
                // The matching first pending entry merged into the disk tail.
                *slot = ticket;
            }
        }
        loaded.next_ticket = self.next_ticket;
        *self = loaded;
    }
}

/// `append(item)`'s write, under the `Flock` lock in `<state>/locks`: skips a repeat of the file's last
/// entry, else appends the line. It never rewrites the file, because the TypeScript TUI appends without
/// the lock and a rename can drop a line it is writing; [`History::load`] trims the file instead.
pub fn save_history(state: &Path, entry: &Value) -> Result<(), lock::Error> {
    let file = history_file(state);
    with_lock(state, &file, || {
        let previous = last_line(&file, TAIL_CHUNK, parse_prompt).ok().flatten();
        if !previous.is_some_and(|previous| jsonc::same(&previous, entry)) {
            append_record(&file, jsonc::stringify(entry) + "\n")?;
        }
        Ok(())
    })
}

/// Reads `file` once under its lock, rewriting it with what `parse` keeps when that changes it, and returns what it
/// kept; `None` when the lock could not be taken.
fn load_healed(state: &Path, file: &Path, parse: impl Fn(&str) -> Vec<Value>) -> Option<Vec<Value>> {
    let mut kept = None;
    let healed = with_lock(state, file, || {
        rewrite(file, |text| {
            let entries = Arc::new(parse(&text));
            let healed = healed_view(text, &entries);
            kept = Some(entries);
            healed
        })
    });
    if let Err(error) = healed {
        log::warn!("{}: {error}", file.display());
    }
    // The rewrite's temporary reference has gone, including on retry or write failure.
    kept.map(|entries| Arc::try_unwrap(entries).ok().expect("rewrite released the entries"))
}

fn history_file(state: &Path) -> PathBuf {
    state.join("prompt-history.jsonl")
}

fn with_lock<T>(state: &Path, file: &Path, f: impl FnOnce() -> io::Result<T>) -> Result<T, lock::Error> {
    lock::with_lock(&state.join("locks"), &file.to_string_lossy(), &lock::Options::default(), f)?
        .map_err(lock::Error::Io)
}

// How often [`rewrite`] reads again after another client changed the file under it.
const REWRITE_ATTEMPTS: usize = 5;

// Rewrites atomically from the current bytes, retrying if they changed during the edit. An unlocked writer can
// preserve both size and timestamp. Sync before renaming; a concurrent append through the old inode can still be
// lost between the final check and rename.
fn rewrite(file: &Path, mut change: impl for<'a> FnMut(Cow<'a, str>) -> Option<Journal<'a>>) -> io::Result<()> {
    for _ in 0..REWRITE_ATTEMPTS {
        let mut old = match fs::File::open(file) {
            Ok(old) => Some(old),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        if let Some(old) = old.as_mut() {
            old.read_to_end(&mut bytes)?;
        }
        let Some(next) = change(String::from_utf8_lossy(&bytes)) else { return Ok(()) };
        let temp = PathBuf::from(format!("{}.{}.{}.tmp", file.display(), std::process::id(), crate::id::v4()));
        let replaced = write_synced(&temp, &next).and_then(|()| {
            if !unchanged(file, old.is_some().then_some(bytes.as_slice()))? {
                return Ok(false);
            }
            opencode_util::busy::rename_synced(&temp, file).map(|()| true)
        });
        if !matches!(replaced, Ok(true)) {
            let _ = fs::remove_file(&temp);
        }
        if !replaced? {
            continue;
        }
        let mut late = Vec::new();
        if let Some(old) = old.as_mut() {
            old.read_to_end(&mut late)?;
        }
        if !late.is_empty() {
            append_text(file, &String::from_utf8_lossy(&late))?;
        }
        return Ok(());
    }
    Err(io::Error::other(format!("{} kept changing while it was rewritten", file.display())))
}

fn write_synced(file: &Path, journal: &Journal<'_>) -> io::Result<()> {
    let mut new = fs::File::create(file)?;
    match journal {
        Journal::Line(line) => new.write_all(line.as_bytes())?,
        Journal::Entries(entries) => {
            let mut writer = BufWriter::new(&mut new);
            jsonc::write_lines(&mut writer, entries)?;
            writer.flush()?;
        }
    }
    new.sync_all()
}

// Whether `file` still holds `read`, the bytes read before, or is still missing (`None`).
fn unchanged(file: &Path, read: Option<&[u8]>) -> io::Result<bool> {
    match fs::File::open(file).and_then(|current| same_bytes(current, read)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(read.is_none()),
        result => result,
    }
}

fn same_bytes(mut current: impl Read, mut remaining: Option<&[u8]>) -> io::Result<bool> {
    let mut chunk = [0; 64 * 1024];
    loop {
        let size = match current.read(&mut chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if size == 0 {
            return Ok(remaining == Some(&[]));
        }
        // Still read through EOF on a mismatch, so a late read error is not hidden.
        remaining = remaining.and_then(|rest| rest.strip_prefix(&chunk[..size]));
    }
}

// `Array.prototype.at`.
/// `parsePromptStash`: entries rebuilt as `{prompt, timestamp}`.
/// Scan backward to decode only the newest valid entries, then restore their file order.
pub fn parse_stash(text: &str) -> Vec<Value> {
    let mut entries: Vec<_> = lines(text)
        .rev()
        .filter_map(|mut entry| {
            let prompt = parse_prompt(entry.get_mut("prompt")?.take())?;
            let timestamp = entry.get_mut("timestamp").filter(|t| t.is_number())?.take();
            Some(stash_record(prompt, timestamp))
        })
        .take(MAX_STASH_ENTRIES)
        .collect();
    entries.reverse();
    entries
}

/// `usePromptStash`: the entries in memory. Each change also goes to the file under its lock
/// ([`save_stash`], [`delete_stash`]), against what the file holds, so entries another client stashed
/// meanwhile stay.
#[derive(Debug)]
pub struct Stash {
    state: PathBuf,
    entries: Vec<Value>,
}

impl Stash {
    /// Loads `<state>/prompt-stash.jsonl` and, under the lock, rewrites it with its valid, retained
    /// entries when that changes it.
    pub fn load(state: &Path) -> Self {
        let file = stash_file(state);
        let entries = load_healed(state, &file, parse_stash)
            .unwrap_or_else(|| parse_stash(&crate::read_lossy(&file).unwrap_or_default()));
        Self { state: state.to_path_buf(), entries }
    }

    pub fn list(&self) -> &[Value] {
        &self.entries
    }

    /// Transfers the loaded entries without cloning their prompt payloads.
    pub fn into_entries(self) -> Vec<Value> {
        self.entries
    }

    pub fn push(&mut self, prompt: Value, now: i64) {
        let entry = stash_entry(prompt, now);
        self.entries.push(entry.clone());
        self.entries = last(std::mem::take(&mut self.entries), MAX_STASH_ENTRIES);
        log_stash(save_stash(&self.state, &entry));
    }

    pub fn pop(&mut self) -> Option<Value> {
        let entry = self.entries.pop()?;
        log_stash(delete_stash(&self.state, &entry));
        Some(entry)
    }

    pub fn remove(&mut self, index: usize) {
        if index >= self.entries.len() {
            return;
        }
        let entry = self.entries.remove(index);
        log_stash(delete_stash(&self.state, &entry));
    }
}

/// A stash entry, `{prompt, timestamp}`.
pub fn stash_entry(prompt: Value, now: i64) -> Value {
    stash_record(prompt, Value::from(now))
}

fn stash_record(prompt: Value, timestamp: Value) -> Value {
    // The JSON macro serializes these expressions by reference, cloning
    // the prompt again. Both values are already owned here.
    let mut fields = Map::with_capacity(2);
    fields.insert("prompt".into(), prompt);
    fields.insert("timestamp".into(), timestamp);
    Value::Object(fields)
}

/// `push`'s write, under the lock: appends the entry. It never trims, as [`save_history`] never does;
/// [`Stash::load`] and the next delete keep the newest 50.
pub fn save_stash(state: &Path, entry: &Value) -> Result<(), lock::Error> {
    let file = stash_file(state);
    with_lock(state, &file, || append_record(&file, jsonc::stringify(entry) + "\n"))
}

/// `pop` and `remove`'s write, under the lock: rereads the file and drops the newest line equal to
/// `entry`, keeping every other entry. An entry the file no longer holds changes nothing.
pub fn delete_stash(state: &Path, entry: &Value) -> Result<(), lock::Error> {
    let file = stash_file(state);
    with_lock(state, &file, || {
        rewrite(&file, |text| {
            let mut entries = parse_stash(&text);
            let index = entries.iter().rposition(|line| jsonc::same(line, entry))?;
            entries.remove(index);
            Some(Journal::Entries(Arc::new(entries)))
        })
    })
}

fn stash_file(state: &Path) -> PathBuf {
    state.join("prompt-stash.jsonl")
}

fn log_stash(result: Result<(), lock::Error>) {
    if let Err(error) = result {
        log::warn!("prompt-stash.jsonl: {error}");
    }
}

/// One `frecency.jsonl` entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Visit {
    pub frequency: f64,
    pub last_open: f64,
}

/// `parseFrecency`: the latest line per path, newest first, at most 1000. Lines are kept as written.
pub fn parse_frecency(text: &str) -> Vec<Value> {
    if text.len() >= 4 * 1024 * 1024 {
        return parse_large_frecency(text);
    }
    let mut latest: IndexMap<String, Value> = IndexMap::new();
    for entry in lines(text) {
        if let Some(path) = entry.get("path").and_then(Value::as_str) {
            latest.insert(path.to_string(), entry);
        }
    }
    rank_frecency(latest.values().map(last_open))
        .into_iter()
        .map(|(pos, _)| std::mem::take(&mut latest[pos]))
        .collect()
}

fn parse_large_frecency(text: &str) -> Vec<Value> {
    // Retain decoded rows for smaller path sets, even when the journal is large from repeated visits.
    let mut lines = text.split('\n').filter(|line| !line.is_empty()).filter_map(|line| {
        serde_json::from_str::<Value>(line).ok().map(|entry| (line, entry))
    });
    let mut latest: IndexMap<String, (Value, &str)> = IndexMap::new();
    for (line, entry) in lines.by_ref() {
        if let Some(path) = entry.get("path").and_then(Value::as_str) {
            if let Some(prior) = latest.get_mut(path) {
                *prior = (entry, line);
                continue;
            }
            latest.insert(path.to_owned(), (entry, line));
            if latest.len() == 2048 {
                // Release decoded rows; the accepted lines can recreate just the winning entries.
                return indexed_frecency(latest, lines);
            }
        }
    }
    rank_frecency(latest.values().map(|(entry, _)| last_open(entry)))
        .into_iter()
        .map(|(pos, _)| std::mem::take(&mut latest[pos].0))
        .collect()
}

fn indexed_frecency<'a>(
    first_entries: IndexMap<String, (Value, &'a str)>,
    rest: impl Iterator<Item = (&'a str, Value)>,
) -> Vec<Value> {
    let mut latest: IndexMap<_, _> =
        first_entries.into_iter().map(|(path, (entry, line))| (path, (last_open(&entry), line))).collect();
    for (line, entry) in rest {
        if let Some(path) = entry.get("path").and_then(Value::as_str) {
            latest.insert(path.to_owned(), (last_open(&entry), line));
        }
    }
    rank_frecency(latest.values().map(|&(opened, _)| opened))
        .into_iter()
        .map(|(pos, _)| serde_json::from_str(latest[pos].1).expect("accepted the same line above"))
        .collect()
}

fn rank_frecency(opens: impl Iterator<Item = f64>) -> Vec<(usize, f64)> {
    // A path keeps its first position, even when a later line replaces its value.
    let mut order: Vec<_> = opens.enumerate().collect();
    let newest_first = |(a_pos, a_open): &(usize, f64), (b_pos, b_open): &(usize, f64)| {
        b_open.total_cmp(a_open).then_with(|| a_pos.cmp(b_pos))
    };
    if order.len() > MAX_FRECENCY_ENTRIES {
        order.select_nth_unstable_by(MAX_FRECENCY_ENTRIES, newest_first);
        order.truncate(MAX_FRECENCY_ENTRIES);
    }
    order.sort_unstable_by(newest_first);
    order
}

fn last_open(entry: &Value) -> f64 {
    entry.get("lastOpen").and_then(Value::as_f64).unwrap_or(f64::NAN)
}

/// `useFrecency`: how often and how recently files were opened, by absolute path, in memory.
/// [`save_frecency`] writes a visit to the file.
#[derive(Debug)]
pub struct Frecency {
    state: PathBuf,
    cwd: PathBuf,
    data: IndexMap<String, Visit>,
}

impl Frecency {
    /// Loads `<state>/frecency.jsonl` and, under the lock, rewrites it with one line per path, the
    /// newest 1000, when that changes it.
    pub fn load(state: &Path, cwd: &Path) -> Self {
        let file = frecency_file(state);
        let data = load_healed(state, &file, parse_frecency)
            .unwrap_or_else(|| parse_frecency(&crate::read_lossy(&file).unwrap_or_default()))
            .iter()
            .filter_map(|entry| Some((entry.get("path")?.as_str()?.to_string(), visit(entry)?)))
            .collect();
        Self { state: state.to_path_buf(), cwd: cwd.to_path_buf(), data }
    }

    pub fn data(&self) -> &IndexMap<String, Visit> {
        &self.data
    }

    pub fn score(&self, path: &str, now: i64) -> f64 {
        self.data
            .get(&resolve(Flavor::NATIVE, &self.cwd, path))
            .map_or(0.0, |visit| visit.frequency / (1.0 + (now as f64 - visit.last_open) / 86_400_000.0))
    }

    pub fn update(&mut self, path: &str, now: i64) {
        match save_frecency(&self.state, &self.cwd, path, now) {
            Ok((path, visit)) => self.record(path, visit),
            Err(error) => log::warn!("frecency.jsonl: {error}"),
        }
    }

    /// Puts a visit [`save_frecency`] wrote in memory, keeping the newest 1000 paths.
    pub fn record(&mut self, path: String, visit: Visit) {
        self.data.insert(path, visit);
        if self.data.len() <= MAX_FRECENCY_ENTRIES {
            return;
        }
        self.data.sort_by(|_, a, _, b| b.last_open.total_cmp(&a.last_open));
        self.data.truncate(MAX_FRECENCY_ENTRIES);
    }
}

/// `updateFrecency(path)`'s write at the time `now`, under the lock: counts one more than the file's
/// latest line for the path, which another client may have written since the load, and appends the
/// line. It never trims; [`Frecency::load`] does. Returns the absolute path and its visit.
pub fn save_frecency(state: &Path, cwd: &Path, path: &str, now: i64) -> Result<(String, Visit), lock::Error> {
    let file = frecency_file(state);
    let path = resolve(Flavor::NATIVE, cwd, path);
    let visit = with_lock(state, &file, || {
        let frequency = last_line(&file, TAIL_CHUNK, |entry| {
            (entry.get("path").and_then(Value::as_str) == Some(&path)).then_some(entry)
        })
        .ok()
        .flatten()
        .and_then(|entry| visit(&entry))
        .map_or(0.0, |visit| visit.frequency);
        let visit = Visit { frequency: frequency + 1.0, last_open: now as f64 };
        append_record(&file, line(&path, &visit) + "\n")?;
        Ok(visit)
    })?;
    Ok((path, visit))
}

fn frecency_file(state: &Path) -> PathBuf {
    state.join("frecency.jsonl")
}

fn visit(entry: &Value) -> Option<Visit> {
    Some(Visit { frequency: entry.get("frequency")?.as_f64()?, last_open: entry.get("lastOpen")?.as_f64()? })
}

fn line(path: &str, visit: &Visit) -> String {
    let mut map = Map::new();
    map.insert("path".into(), Value::String(path.into()));
    map.insert("frequency".into(), jsonc::number(visit.frequency));
    map.insert("lastOpen".into(), jsonc::number(visit.last_open));
    jsonc::stringify(&Value::Object(map))
}

// `path.resolve(cwd, path)` by the rules of `flavor`: on Windows `\` separates and a rooted cwd without a drive takes
// the working directory's, as TypeScript records the path.
fn resolve(flavor: Flavor, cwd: &Path, path: &str) -> String {
    flavor.resolve(&[&cwd.to_string_lossy(), path])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_history_budget_keeps_the_newest_prompt_and_skips_older_records() {
        let prefix = "{\"text\":\"new:";
        let suffix = "\",\"pasted\":[]}";
        for size in [MAX_HISTORY_BYTES - 1, MAX_HISTORY_BYTES, MAX_HISTORY_BYTES + 1] {
            let mut journal = String::with_capacity(size + 128);
            journal.push_str("{\"text\":\"old\",\"pasted\":[]}\ninvalid\n");
            journal.push_str(prefix);
            journal.extend(std::iter::repeat_n('x', size - prefix.len() - suffix.len()));
            journal.push_str(suffix);
            journal.push_str("\n{\"text\":0,\"pasted\":[]}\n");
            let entries = parse_history(&journal);
            assert_eq!(entries.len(), 1);
            let text = entries[0]["text"].as_str().unwrap();
            assert!(text.starts_with("new:"));
            assert_eq!(text.len(), size - prefix.len() - suffix.len() + "new:".len());
        }
        let tiny = "{\"text\":\"a\",\"pasted\":[]}\ninvalid\n{\"text\":\"b\",\"pasted\":[]}\n";
        let entries = parse_history(tiny);
        assert_eq!(entries.iter().map(|entry| entry["text"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "b"]);
    }

    fn prompt(text: &str) -> Value {
        json!({"text": text, "pasted": [], "extra": 1})
    }

    fn body(entries: &[Value]) -> String {
        let mut out = Vec::new();
        jsonc::write_lines(&mut out, entries).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn render(journal: Journal<'_>) -> Cow<'_, str> {
        match journal {
            Journal::Line(line) => line,
            Journal::Entries(entries) => Cow::Owned(body(&entries)),
        }
    }

    #[test]
    fn healing_borrows_only_the_exact_large_canonical_suffix() {
        let entry = json!({"text": "emoji 雪\n\t", "pasted": [], "files":[{
            "uri": format!("data:application/pdf;base64,{}", "A".repeat(MAX_HISTORY_BYTES)),
            "mention":{"start":0,"end":7}, "name":"r.pdf"
        }], "integer": u64::MAX, "negative": i64::MIN});
        let entries = Arc::new(vec![entry]);
        let line = body(&entries);
        let text = format!("broken\n{line}");
        let healed = healed_view(Cow::Borrowed(&text), &entries).map(render).unwrap();
        assert!(matches!(healed, Cow::Borrowed(_)));
        assert_eq!(healed.as_ptr(), text.as_bytes()[7..].as_ptr());
        assert_eq!(healed.as_ref(), line);
        assert!(healed_view(Cow::Borrowed(&line), &entries).map(render).is_none());
        assert!(matches!(healed_view(Cow::Owned(text.clone()), &entries).map(render), Some(Cow::Owned(_))));
        for text in [
            text.trim_end_matches('\n').to_owned(),
            text.replace('\n', "\r\n"),
            format!("{text}bad\n"),
            format!("broken\n{line}unexpected"),
        ] {
            let expected = healed_body(&text, &entries).map(render);
            let actual = healed_view(Cow::Borrowed(&text), &entries).map(render);
            assert_eq!(actual.as_deref(), expected.as_deref());
            assert!(!matches!(actual, Some(Cow::Borrowed(_))));
        }
        let mut float = entries[0].clone();
        float["fraction"] = json!(-0.0);
        let entries = Arc::new(vec![float]);
        let canonical = body(&entries);
        let text = format!("broken\n{canonical}");
        let actual = healed_view(Cow::Borrowed(&text), &entries).map(render);
        assert_eq!(actual.as_deref(), Some(canonical.as_str()));
        assert!(matches!(actual, Some(Cow::Owned(_))));
    }

    #[test]
    fn healing_single_entry_reuses_its_exact_canonical_line() {
        let first = json!({"text": "雪\n\t", "pasted": [], "custom": [1e-7, -0.0, true]});
        let second = prompt("other");
        for entries in [Vec::new(), vec![first.clone()], vec![first.clone(), second]] {
            let entries = Arc::new(entries);
            let canonical = body(&entries);
            for text in [
                canonical.clone(),
                canonical.trim_end_matches('\n').to_owned(),
                format!("broken\n{canonical}"),
                canonical.replace('\n', "\r\n"),
                format!("{canonical}broken\n"),
            ] {
                let previous = (!entries.is_empty() && !holds(&text, &entries))
                    .then(|| body(&entries));
                assert_eq!(healed_body(&text, &entries).map(render).as_deref(), previous.as_deref());
            }
        }
        let large = json!({"text": "", "pasted": [], "files": [{
            "uri": format!("data:application/pdf;base64,{}", "A".repeat(1024 * 1024)),
            "mime": "application/pdf"
        }]});
        let entries = Arc::new(vec![large]);
        let canonical = body(&entries);
        assert_eq!(healed_body(&canonical, &entries).map(render), None);
        assert_eq!(healed_body(&format!("broken\n{canonical}"), &entries).map(render).as_deref(), Some(canonical.as_str()));
    }

    #[test]
    fn body_writes_the_same_canonical_lines_without_per_entry_strings() {
        let values = [
            json!({"text": "雪\n\t", "pasted": [], "extra": [1e-7, -0.0, true]}),
            json!({"text": "file", "pasted": [], "files": [{"uri": format!("data:application/pdf;base64,{}", "A".repeat(1024 * 1024))}]}),
            json!([0, null, {"Nested": "🦀"}]),
        ];
        for count in 0..=values.len() {
            let entries = &values[..count];
            let expected: String = entries.iter().map(|entry| jsonc::stringify(entry) + "\n").collect();
            assert_eq!(body(entries), expected);
        }
    }

    #[test]
    fn history_heals_and_appends() {
        let state = opencode_util::temp::tempdir().unwrap();
        let file = state.path().join("prompt-history.jsonl");
        fs::write(&file, "{\"text\":\"a\",\"pasted\":[]}\nbroken\n{\"text\":1}\n").unwrap();
        let mut history = History::load(state.path());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"text\":\"a\",\"pasted\":[]}\n");
        assert!(history.append(prompt("b")));
        assert!(!history.append(prompt("b")));
        assert!(history.entries().iter().map(Arc::as_ref).eq(&[json!({"text": "a", "pasted": []}), prompt("b")]));
        for index in 0..60 {
            history.append(prompt(&index.to_string()));
        }
        assert_eq!(history.entries().len(), MAX_HISTORY_ENTRIES);
    }

    fn schedule(history: &mut History, entry: Value) -> u64 {
        history.append_tracked(Arc::new(entry)).unwrap()
    }

    fn complete(history: &mut History, ticket: u64, next: Value) {
        history.replace_tracked(ticket, Arc::new(next));
    }

    #[test]
    fn shared_memory_entries_do_not_consume_write_tickets() {
        let mut history = History::default();
        let entry = Arc::new(prompt("no writer"));
        assert!(history.append_shared(entry.clone()));
        assert!(Arc::ptr_eq(&history.entries()[0], &entry));
        assert!(!history.append_shared(Arc::new(prompt("no writer"))));
        assert_eq!(history.append_tracked(Arc::new(prompt("scheduled"))), Some(0));
        assert_eq!(history.entries().len(), 2);
    }

    #[test]
    fn pending_history_and_writer_share_entry_identity() {
        let mut history = History::default();
        let queued = Arc::new(prompt("inline"));
        let ticket = history.append_tracked(queued.clone()).unwrap();
        assert!(Arc::ptr_eq(&history.entries()[0], &queued));

        let persisted = Arc::new(prompt("stored"));
        history.replace_tracked(ticket, persisted.clone());
        assert!(Arc::ptr_eq(&history.entries()[0], &persisted));
        assert_eq!(*queued, prompt("inline"));
    }

    #[test]
    fn history_replaces_the_scheduled_copy_of_a_repeated_prompt() {
        let mut history = History::default();
        let earlier = schedule(&mut history, prompt("a"));
        assert!(history.append(prompt("b")));
        let later = schedule(&mut history, prompt("a"));
        complete(&mut history, earlier, prompt("first kept file"));
        assert!(history.entries().iter().map(Arc::as_ref).eq(&[prompt("first kept file"), prompt("b"), prompt("a")]));
        complete(&mut history, later, prompt("second kept file"));
        assert!(history.entries().iter().map(Arc::as_ref).eq(&[
            prompt("first kept file"),
            prompt("b"),
            prompt("second kept file")
        ]));
    }

    #[test]
    fn history_does_not_apply_an_evicted_completion_to_a_new_copy() {
        let mut history = History::default();
        let evicted = schedule(&mut history, prompt("a"));
        for i in 0..MAX_HISTORY_ENTRIES {
            assert!(history.append(prompt(&format!("other {i}"))));
        }
        let latest = schedule(&mut history, prompt("a"));
        complete(&mut history, evicted, prompt("evicted"));
        assert_eq!(history.entries().last().map(Arc::as_ref), Some(&prompt("a")));
        complete(&mut history, latest, prompt("latest"));
        assert_eq!(history.entries().last().map(Arc::as_ref), Some(&prompt("latest")));
    }

    #[test]
    fn history_preserves_completion_ticket_through_early_load() {
        let state = opencode_util::temp::tempdir().unwrap();
        save_history(state.path(), &prompt("disk")).unwrap();
        let mut history = History::default();
        let scheduled = schedule(&mut history, prompt("pending"));
        history.finish_load(History::load(state.path()));
        complete(&mut history, scheduled, prompt("kept"));
        assert!(history.entries().iter().map(Arc::as_ref).eq(&[prompt("disk"), prompt("kept")]));
    }

    #[test]
    fn history_keeps_ticket_when_pending_entry_matches_disk_tail() {
        let state = opencode_util::temp::tempdir().unwrap();
        save_history(state.path(), &prompt("same")).unwrap();
        let mut history = History::default();
        let scheduled = schedule(&mut history, prompt("same"));
        history.finish_load(History::load(state.path()));
        complete(&mut history, scheduled, prompt("kept"));
        assert!(history.entries().iter().map(Arc::as_ref).eq(&[prompt("kept")]));
    }

    #[test]
    fn last_line_reads_backwards_like_lines() {
        let state = opencode_util::temp::tempdir().unwrap();
        let file = state.path().join("lines.jsonl");
        let texts = [
            "",
            "\n\n",
            "{\"text\":\"a\",\"pasted\":[]}\n",
            "{\"text\":\"a\",\"pasted\":[]}",
            "{\"text\":\"a\",\"pasted\":[]}\n{\"text\":\"é😀 long enough to split\",\"pasted\":[1]}\r\nbroken\n{\"text\":1}\n\n",
            "broken\n{\"text\":\"b\",\"pasted\":[]}\n{\"text\":\"c\",\"pasted\":[]}\n{\"x\n",
            "{\"text\":\"\u{ff}\",\"pasted\":[]}\n\u{ff}\n",
        ];
        for text in texts {
            fs::write(&file, text).unwrap();
            let expected = lines(text).filter(is_prompt).last();
            for chunk in 1..=text.len() as u64 + 1 {
                let found = last_line(&file, chunk, |entry| is_prompt(&entry).then_some(entry)).unwrap();
                assert_eq!(found, expected, "{text:?} in pieces of {chunk}");
            }
        }
        assert_eq!(last_line(&state.path().join("missing"), 4, Some).unwrap(), None);
    }

    #[test]
    fn save_deduplicates_a_wide_record_before_a_broken_tail() {
        let state = opencode_util::temp::tempdir().unwrap();
        let path = history_file(state.path());
        let entry = prompt(&"é😀".repeat(TAIL_CHUNK as usize / 2));
        let mut contents = jsonc::stringify(&entry).into_bytes();
        assert!(contents.len() > 2 * TAIL_CHUNK as usize);
        contents.extend_from_slice(b"\r\ninvalid \xff\n");
        fs::write(&path, &contents).unwrap();
        assert_eq!(last_line(&path, TAIL_CHUNK, parse_prompt).unwrap(), Some(entry.clone()));
        save_history(state.path(), &entry).unwrap();
        assert_eq!(fs::read(&path).unwrap(), contents);
    }

    #[test]
    fn save_preserves_a_valid_unterminated_history_entry() {
        let state = opencode_util::temp::tempdir().unwrap();
        let path = history_file(state.path());
        let old = prompt("old");
        let new = prompt("new");
        fs::write(&path, jsonc::stringify(&old)).unwrap();
        save_history(state.path(), &new).unwrap();
        assert_eq!(parse_history(&fs::read_to_string(path).unwrap()), [old, new]);
    }

    #[test]
    fn history_keeps_both_records_after_unterminated_tail() {
        let state = opencode_util::temp::tempdir().unwrap();
        let state = state.path();
        let history = history_file(state);
        fs::write(&history, jsonc::stringify(&prompt("a"))).unwrap();
        save_history(state, &prompt("b")).unwrap();
        assert_eq!(parse_history(&fs::read_to_string(history).unwrap()), [prompt("a"), prompt("b")]);
    }

    #[test]
    fn stash_keeps_both_records_after_unterminated_tail() {
        let state = opencode_util::temp::tempdir().unwrap();
        let state = state.path();
        let stash = stash_file(state);
        let (a, b) = (stash_entry(prompt("a"), 1), stash_entry(prompt("b"), 2));
        fs::write(&stash, jsonc::stringify(&a)).unwrap();
        save_stash(state, &b).unwrap();
        assert_eq!(parse_stash(&fs::read_to_string(stash).unwrap()), [a, b]);
    }

    #[test]
    fn frecency_reloads_increment_after_unterminated_tail() {
        let state = opencode_util::temp::tempdir().unwrap();
        let state = state.path();
        let frecency = frecency_file(state);
        let cwd = std::env::current_dir().unwrap();
        let key = resolve(Flavor::NATIVE, &cwd, "example");
        fs::write(&frecency, line(&key, &Visit { frequency: 3.0, last_open: 1.0 })).unwrap();
        let (_, saved) = save_frecency(state, &cwd, "example", 2).unwrap();
        assert_eq!(saved.frequency, 4.0);
        assert_eq!(Frecency::load(state, &cwd).data()[&key].frequency, 4.0);
    }

    #[test]
    fn history_append_does_not_join_a_torn_tail_to_the_new_prompt() {
        let state = opencode_util::temp::tempdir().unwrap();
        let file = history_file(state.path());
        let a = jsonc::stringify(&prompt("a"));
        fs::write(&file, format!("{a}\n{{\"text\":")).unwrap();
        save_history(state.path(), &prompt("b")).unwrap();
        assert_eq!(parse_history(&fs::read_to_string(file).unwrap()), [prompt("a"), prompt("b")]);
    }

    #[test]
    fn a_failed_append_is_an_error() {
        let state = opencode_util::temp::tempdir().unwrap();
        for name in ["prompt-stash.jsonl", "prompt-history.jsonl", "frecency.jsonl"] {
            fs::create_dir(state.path().join(name)).unwrap();
        }
        assert!(save_stash(state.path(), &stash_entry(prompt("a"), 1)).is_err());
        assert!(save_history(state.path(), &prompt("a")).is_err());
        assert!(save_frecency(state.path(), Path::new("/w"), "a", 1).is_err());
    }

    #[test]
    fn taking_loaded_stash_entries_keeps_order_and_storage() {
        let entries = parse_stash(concat!(
            "{\"timestamp\":1,\"prompt\":{\"pasted\":[],\"text\":\"старый 🦀\"}}\n",
            "invalid\n",
            "{\"timestamp\":2,\"prompt\":{\"pasted\":[],\"text\":\"новый\"}}\n",
        ));
        assert_eq!(entries.len(), 2);
        let original = entries.as_ptr();
        let stash = Stash { state: PathBuf::new(), entries };
        let moved = stash.into_entries();
        assert_eq!(moved.as_ptr(), original);
        assert_eq!(moved[0]["prompt"]["text"], "старый 🦀");
        assert_eq!(moved[1]["prompt"]["text"], "новый");
    }

    #[test]
    fn stash_parser_keeps_the_newest_valid_entries_in_file_order() {
        let mut file = String::from("not JSON\n");
        for i in 0..60 {
            let entry = stash_entry(prompt(&i.to_string()), i);
            file.push_str(&jsonc::stringify(&entry));
            file.push_str("\n{\"prompt\":{\"text\":\"invalid\",\"pasted\":[]},\"timestamp\":\"not numeric\"}\n");
        }
        // No final newline; invalid rows do not consume a retained slot.
        file.push_str(&jsonc::stringify(&stash_entry(prompt("last"), 60)));
        let expected =
            (11..60).map(|i| stash_entry(prompt(&i.to_string()), i)).chain([stash_entry(prompt("last"), 60)]);
        assert_eq!(parse_stash(&file), expected.collect::<Vec<_>>());
    }

    #[test]
    fn stash_record_moves_the_prompt_without_changing_jsonl() {
        let input = json!({
            "text": "черновик 🦀",
            "pasted": [],
            "files": [{"uri": format!("data:image/png;base64,{}", "A".repeat(65_536))}],
        });
        let old = json!({"prompt": input, "timestamp": -5});
        let storage = input["files"][0]["uri"].as_str().unwrap().as_ptr();
        let moved = stash_entry(input, -5);
        assert_eq!(moved["prompt"]["files"][0]["uri"].as_str().unwrap().as_ptr(), storage);
        assert_eq!(jsonc::stringify(&moved), jsonc::stringify(&old));

        let records = parse_stash(
            "{\"prompt\":{\"text\":\"fraction\",\"pasted\":[]},\"timestamp\":-0.5,\"ignored\":true}\n",
        );
        assert_eq!(
            jsonc::stringify(&records[0]),
            r#"{"prompt":{"text":"fraction","pasted":[]},"timestamp":-0.5}"#,
        );
    }

    #[test]
    fn stash_pushes_pops_and_removes() {
        let state = opencode_util::temp::tempdir().unwrap();
        let mut stash = Stash::load(state.path());
        stash.push(prompt("a"), 1);
        stash.push(prompt("b"), 2);
        let file = state.path().join("prompt-stash.jsonl");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "{\"prompt\":{\"text\":\"a\",\"pasted\":[],\"extra\":1},\"timestamp\":1}\n{\"prompt\":{\"text\":\"b\",\"pasted\":[],\"extra\":1},\"timestamp\":2}\n"
        );
        assert_eq!(stash.pop().unwrap()["timestamp"], 2);
        stash.remove(0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "");
    }

    /// The TypeScript TUI's `push`: one appended line, without the lock.
    fn ts_stash(file: &Path, text: &str, timestamp: i64) {
        append_text(
            file,
            &format!(
                "{{\"prompt\":{{\"text\":\"{text}\",\"files\":[],\"agents\":[],\"skills\":[],\"pasted\":[]}},\"timestamp\":{timestamp}}}\n"
            ),
        )
        .unwrap();
    }

    fn stash_texts(file: &Path) -> Vec<String> {
        parse_stash(&fs::read_to_string(file).unwrap())
            .iter()
            .map(|entry| entry["prompt"]["text"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn streaming_rewrite_keeps_exact_jsonl_and_a_final_newline() {
        let state = opencode_util::temp::tempdir().unwrap();
        let file = state.path().join("rewrite.jsonl");
        let entries = [
            json!({"text": "a\n\t🦀", "number": -0.0}),
            json!({"text": "x".repeat(1024 * 1024), "pasted": []}),
            json!({"text": "b", "number": 1e21, "ordered": {"b": 2, "a": 1}}),
        ];
        let expected: String = entries.iter().map(|entry| jsonc::stringify(entry) + "\n").collect();
        write_synced(&file, &Journal::Entries(Arc::new(entries.into()))).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), expected);
        write_synced(&file, &Journal::Entries(Arc::default())).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"");
    }

    /// The TypeScript TUI rewrites the file from memory, without the lock, between this client's read
    /// and its replace: the change is made again against what the file now holds.
    #[test]
    fn a_rewrite_redoes_its_change_when_another_client_rewrote_the_file() {
        let state = opencode_util::temp::tempdir().unwrap();
        let file = state.path().join("prompt-stash.jsonl");
        ts_stash(&file, "a", 1);
        ts_stash(&file, "b", 2);
        let ts = fs::read_to_string(&file).unwrap().replace("\"b\"", "\"c\"").replace(":2}", ":3}");
        let mut reads = Vec::new();
        rewrite(&file, |text| {
            reads.push(text.to_string());
            if reads.len() == 1 {
                // TS pops `b` and stashes `c`: `writeText` truncates and writes its list.
                fs::write(&file, &ts).unwrap();
            }
            let mut entries = parse_stash(&text);
            entries.retain(|entry| entry["prompt"]["text"] != "a");
            Some(Journal::Entries(Arc::new(entries)))
        })
        .unwrap();
        assert_eq!(reads.len(), 2);
        assert_eq!(stash_texts(&file), ["c"]);
    }

    #[test]
    fn frecency_paths_resolve_like_path_resolve() {
        let (p, w) = (Flavor::Posix, Flavor::Windows);
        // `path.posix.resolve(cwd, path)` and `path.win32.resolve(cwd, path)`.
        for (flavor, cwd, path, expected) in [
            (p, "/project", "src/main.rs", "/project/src/main.rs"),
            (p, "/project", "../x/./y.rs", "/x/y.rs"),
            (p, "/project", "/abs/z.rs", "/abs/z.rs"),
            (p, "/", "../..", "/"),
            (w, "C:\\project", "src/main.rs", "C:\\project\\src\\main.rs"),
            (w, "C:\\project", "..\\x/./y.rs", "C:\\x\\y.rs"),
            (w, "C:\\project", "D:/abs/z.rs", "D:\\abs\\z.rs"),
            (w, "C:\\project", "\\abs\\z.rs", "C:\\abs\\z.rs"),
            (w, "\\\\srv\\share\\p", "..\\..\\q.rs", "\\\\srv\\share\\q.rs"),
            (w, "c:/Project/", "src\\main.rs", "c:\\Project\\src\\main.rs"),
        ] {
            assert_eq!(resolve(flavor, Path::new(cwd), path), expected, "{flavor:?} {cwd} {path}");
        }
    }
}
