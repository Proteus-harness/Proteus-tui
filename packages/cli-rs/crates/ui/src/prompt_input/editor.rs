//! Launches the external editor and realigns mentions to the edited text.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// Writes `text` to a temporary file, runs the editor on it, and reads it back: `None` when it came back empty.
pub fn edit(command: &str, text: &str, cwd: &Path) -> Result<Option<String>, String> {
    let file = create(text).map_err(|error| error.to_string())?;
    let result = run(command, &file, cwd);
    let _ = std::fs::remove_file(&file);
    result
}

/// Use an owner-only, newly created temp file: the draft may contain a pasted secret.
fn create(text: &str) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    let mut stamp =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    loop {
        let file = std::env::temp_dir().join(format!("{stamp}.md"));
        match options.open(&file) {
            Ok(mut handle) => {
                let written = handle.write_all(text.as_bytes());
                if written.is_err() {
                    let _ = std::fs::remove_file(&file);
                }
                return written.map(|()| file);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => stamp += 1,
            Err(error) => return Err(error),
        }
    }
}

fn run(command: &str, file: &Path, cwd: &Path) -> Result<Option<String>, String> {
    let mut child = editor_command(command, file);
    if cwd.is_dir() {
        child.current_dir(cwd);
    }
    let status = child.status().map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(format!("Editor exited with {}", exit_reason(&status)));
    }
    let content = std::fs::read_to_string(file).map_err(|error| error.to_string())?;
    Ok((!content.is_empty()).then_some(content))
}

#[cfg(not(windows))]
fn editor_command(command: &str, file: &Path) -> Command {
    // `editor.split(" ")`: arguments are separated by single spaces, without quoting.
    let mut parts = command.split(' ');
    let mut child = Command::new(parts.next().unwrap_or_default());
    child.args(parts).arg(file);
    child
}

/// `spawn(..., { shell: true })`: Node runs `%ComSpec%` (else `cmd.exe`) on the command line
/// [`shell_command_line`] builds, so `code` (a `.cmd`) and other batch files start.
#[cfg(windows)]
fn editor_command(command: &str, file: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut child = Command::new(std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into()));
    child.raw_arg(shell_command_line(command, &file.to_string_lossy()));
    child
}

/// The arguments Node gives `cmd.exe` for a shell spawn: `/d /s /c "<editor> <file>"`, verbatim. `/s` strips the
/// outer quotes, so the editor string reaches cmd as written. TS leaves the file bare, which splits a temp path with
/// a space; this quotes it, which also keeps `&` and `^` literal (`parity/deviations/DW6-editor-file-quoted.md`).
/// cmd still expands a defined `%VAR%` inside quotes, as it does for TS; a Windows path holds no `"`.
#[cfg(any(windows, test))]
fn shell_command_line(command: &str, file: &str) -> String {
    format!("/d /s /c \"{command} \"{file}\"\"")
}

fn exit_reason(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(status) {
        let name = match signal {
            1 => "SIGHUP".to_owned(),
            2 => "SIGINT".to_owned(),
            3 => "SIGQUIT".to_owned(),
            6 => "SIGABRT".to_owned(),
            9 => "SIGKILL".to_owned(),
            15 => "SIGTERM".to_owned(),
            other => other.to_string(),
        };
        return format!("signal {name}");
    }
    format!("code {}", status.code().map_or_else(|| "null".to_owned(), |code| code.to_string()))
}

/// Drops the trailing line break that editors add to a one-line text (`normalizePromptContent`).
pub fn normalize(content: &str) -> String {
    normalized(content).to_owned()
}

/// The editor's already-owned file content can keep its allocation.
pub fn normalize_owned(mut content: String) -> String {
    content.truncate(normalized(&content).len());
    // A file changed while it was being read can leave spare storage. Keep
    // the same tight result as the borrowed normalizer, even in that case.
    content.into_boxed_str().into_string()
}

fn normalized(content: &str) -> &str {
    for ending in ["\r\n", "\n"] {
        if let Some(body) = content.strip_suffix(ending) {
            return if body.contains(['\n', '\r']) { content } else { body };
        }
    }
    content
}

/// A mention's range: offsets as the cursor counts them, and its text.
#[derive(Clone, Debug, PartialEq)]
pub struct Mention {
    pub start: u32,
    pub end: u32,
    pub text: String,
}

/// An occurrence of a mention's text: its ending byte index and starting cursor offset.
#[derive(Clone, Copy, Debug)]
struct Candidate {
    end: usize,
    offset: u32,
}

/// The coalesced union of occurrences in prior spelling groups.
#[derive(Default)]
struct Protected(BTreeMap<usize, usize>);

impl Protected {
    fn overlaps(&self, start: usize, end: usize) -> bool {
        self.0.range(..end).next_back().is_some_and(|(_, &right)| right > start)
    }

    fn add(&mut self, mut start: usize, mut end: usize) {
        if let Some((&left, &right)) = self.0.range(..=start).next_back()
            && right >= start
        {
            if right >= end {
                return;
            }
            self.0.remove(&left);
            start = left;
        }
        while let Some((&left, &right)) = self.0.range(start..=end).next() {
            self.0.remove(&left);
            end = end.max(right);
        }
        self.0.insert(start, end);
    }
}

/// `realignPromptMentions`: longer texts claim their occurrences first, so a short mention never takes part of a
/// longer one. `offset` gives the cursor offset of a byte index of `content`, from the buffer that shows it.
pub fn realign_mentions(
    content: &str,
    mentions: &[Option<Mention>],
    offset: impl Fn(usize) -> u32,
) -> Vec<Option<Mention>> {
    let mut aligned = vec![None; mentions.len()];
    let mut groups: Vec<(&str, Vec<(usize, &Mention)>)> = Vec::new();
    for (index, mention) in mentions.iter().enumerate() {
        let Some(mention) = mention else { continue };
        // An empty text occurs everywhere; such a mention stays as it is.
        if mention.text.is_empty() {
            aligned[index] = Some(mention.clone());
            continue;
        }
        let text = mention.text.as_str();
        match groups.iter_mut().find(|(key, _)| *key == text) {
            Some((_, items)) => items.push((index, mention)),
            None => groups.push((text, vec![(index, mention)])),
        }
    }
    let units = |text: &str| text.encode_utf16().count();
    groups.sort_by(|(left, _), (right, _)| {
        units(right).cmp(&units(left)).then_with(|| opencode_api_types::js::locale_compare(left, right))
    });
    let mut protected = Protected::default();
    let group_count = groups.len();
    for (group, (text, items)) in groups.into_iter().enumerate() {
        // A later (shorter) group must respect every occurrence, even when
        // an older group already blocked it. Peers in this group don't block one another.
        let mut pending = Vec::new();
        let available = content.match_indices(text).filter_map(|(start, matched)| {
            let end = start + matched.len();
            if group + 1 < group_count {
                pending.push((start, end));
            }
            (!protected.overlaps(start, end)).then(|| Candidate { end, offset: offset(start) })
        });
        let mut place = |index: usize, candidate: Candidate| {
            aligned[index] =
                Some(Mention { start: candidate.offset, end: offset(candidate.end), text: text.to_owned() });
        };
        if let [(index, mention)] = items.as_slice() {
            // The DP's sole matched pair is nearest; a tie takes the first.
            if let Some(candidate) = available.min_by_key(|candidate| candidate.offset.abs_diff(mention.start)) {
                place(*index, candidate);
            }
        } else {
            for (index, candidate) in assign(items, &available.collect::<Vec<_>>()) {
                place(index, candidate);
            }
        }
        for (start, end) in pending {
            protected.add(start, end);
        }
    }
    aligned
}

/// Pair in order, maximizing the number of pairs before minimizing offset distance.
fn assign(mut items: Vec<(usize, &Mention)>, candidates: &[Candidate]) -> Vec<(usize, Candidate)> {
    let shorter = items.len().min(candidates.len());
    if shorter == 0 {
        return Vec::new();
    }
    items.sort_by(|left, right| left.1.start.cmp(&right.1.start).then(left.0.cmp(&right.0)));
    let extra = items.len().abs_diff(candidates.len());
    if extra == 0 {
        // The only maximum matching pairs the two equal-sized lists in order.
        return items.into_iter().zip(candidates).map(|((index, _), occurrence)| (index, *occurrence)).collect();
    }

    // Every maximum matching must pair all of the shorter list. The longer
    // index is its paired index plus the number of skips, which bounds the DP.
    let indices = |short, skipped| {
        let long = short + skipped;
        if items.len() < candidates.len() { (short, long) } else { (long, short) }
    };
    let at = |short, skipped| skipped * shorter + short;
    let mut paired = vec![true; (extra + 1) * shorter];
    let mut costs = vec![0u64; shorter + 1];
    for skipped in (0..=extra).rev() {
        for short in (0..shorter).rev() {
            let (item, candidate) = indices(short, skipped);
            let distance = items[item].1.start.abs_diff(candidates[candidate].offset);
            let pair = costs[short + 1] + u64::from(distance);
            // The right column's cost skips the longer item. As before, pairing wins ties.
            if skipped == extra || pair <= costs[short] {
                costs[short] = pair;
            } else {
                paired[at(short, skipped)] = false;
            }
        }
    }
    drop(costs);

    let mut pairs = Vec::with_capacity(shorter);
    let mut skipped = 0;
    for short in 0..shorter {
        while !paired[at(short, skipped)] {
            skipped += 1;
        }
        let (item, candidate) = indices(short, skipped);
        pairs.push((items[item].0, candidates[candidate]));
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_normalization_preserves_exact_text_and_tight_storage() {
        for content in ["", "\n", "\r\n", "\r", "a\n", "a\r\n", "a\rb\n", "a\nb\r\n", "雪🧪\n", "\n\n"] {
            let expected = normalize(content);
            assert_eq!(normalize_owned(content.to_owned()), expected);
            let mut spare = String::with_capacity(content.len() + 4096);
            spare.push_str(content);
            let owned = normalize_owned(spare);
            assert_eq!(owned, expected);
            assert_eq!(owned.capacity(), owned.len());
        }
        let content = "large document\r\n".repeat(64 * 1024).into_boxed_str().into_string();
        let pointer = content.as_ptr();
        let expected = normalize(&content);
        let owned = normalize_owned(content);
        assert_eq!(owned, expected);
        assert_eq!(owned.as_ptr(), pointer);
    }

    #[test]
    fn rejected_occurrences_still_block_later_mentions_but_need_no_offsets() {
        use std::cell::Cell;

        // "cd" overlaps "abc" and is rejected; its unclaimed "d" still blocks the third group.
        let content = "abcd d abcd";
        let item = |start, text: &str| Some(Mention { start, end: start + text.len() as u32, text: text.into() });
        let calls = Cell::new(0);
        let result = realign_mentions(content, &[item(0, "abc"), item(2, "cd"), item(3, "d")], |at| {
            calls.set(calls.get() + 1);
            at as u32
        });
        assert_eq!(result, [item(0, "abc"), None, item(5, "d")]);
        assert_eq!(calls.get(), 5);
    }

    #[test]
    fn normalize_drops_the_break_after_one_line() {
        assert_eq!(normalize("hello\n"), "hello");
        assert_eq!(normalize("hello\r\n"), "hello");
        assert_eq!(normalize("a\nb\n"), "a\nb\n");
        assert_eq!(normalize("a\r\nb\r\n"), "a\r\nb\r\n");
        assert_eq!(normalize("plain"), "plain");
    }

    #[test]
    fn mentions_realign_as_typescript_does() {
        let at = |start, end, text: &str| Some(Mention { start, end, text: text.to_owned() });
        let realign = |text: &str, mentions: &[Option<Mention>]| realign_mentions(text, mentions, |index| index as u32);
        // Many occurrences align without a deep recursion.
        assert_eq!(realign(&"@x ".repeat(100_000), &[at(299_997, 299_999, "@x")]), [at(299_997, 299_999, "@x")]);
        // The longer text in UTF-16 claims an overlap.
        assert_eq!(realign("@abc日日", &[at(0, 0, "@abc"), at(0, 0, "c日日")]), [at(0, 4, "@abc"), None]);
        // A mention without text stays.
        assert_eq!(realign("x @a", &[at(3, 3, ""), at(0, 2, "@a"), None]), [at(3, 3, ""), at(2, 4, "@a"), None]);
    }

    #[test]
    fn single_mentions_keep_ties_and_blocked_groups_still_claim_occurrences() {
        let at = |start, end, text: &str| Some(Mention { start, end, text: text.to_owned() });
        let calls = std::cell::RefCell::new(Vec::new());
        let offset = |index| {
            calls.borrow_mut().push(index);
            index as u32
        };
        let tie = realign_mentions("@x  @x", &[at(2, 2, "@x")], offset);
        assert_eq!(tie, [at(0, 2, "@x")]);
        assert_eq!(calls.take(), [0, 4, 2]);

        // The middle group may not bind, but still claims its range against
        // the last group, whose occurrence does not overlap the first.
        let lower = realign_mentions("abcdeFG", &[at(5, 7, "FG"), at(3, 7, "deFG"), at(0, 5, "abcde")], offset);
        assert_eq!(lower, [None, None, at(0, 5, "abcde")]);
        // Blocked occurrences reserve their byte ranges without converting offsets.
        assert_eq!(calls.take(), [0, 5]);
    }

    #[test]
    fn repeated_mentions_preserve_order_nearest_offsets_and_pair_first_ties() {
        let mention = |start| Some(Mention { start, end: start + 2, text: "@a".to_owned() });
        let align = |text, mentions: &[Option<Mention>]| realign_mentions(text, mentions, |at| at as u32);
        // Equal counts pair in old-offset order, then go back to input order.
        assert_eq!(align("@a  @a", &[mention(18), mention(0)]), [mention(4), mention(0)]);
        // With surplus occurrences, keep the earliest equally good one.
        assert_eq!(align("@a  @a  @a", &[mention(2), mention(6)]), [mention(0), mention(4)]);
        // With surplus mentions, keep the earlier input on equal old offsets.
        assert_eq!(align("@a  @a", &[mention(2), mention(2), mention(6)]), [mention(0), mention(4), None]);
    }

    #[test]
    fn the_shell_command_line_quotes_only_the_file() {
        let cases = [
            ("notepad", r"C:\Temp\1.md", r#"/d /s /c "notepad "C:\Temp\1.md"""#),
            ("code --wait", r"C:\Users\A B\Temp\1.md", r#"/d /s /c "code --wait "C:\Users\A B\Temp\1.md"""#),
            ("notepad", r"C:\a&b\1.md", r#"/d /s /c "notepad "C:\a&b\1.md"""#),
            ("notepad", r"C:\a^b\1.md", r#"/d /s /c "notepad "C:\a^b\1.md"""#),
            ("notepad", r"C:\100%\1.md", r#"/d /s /c "notepad "C:\100%\1.md"""#),
            (
                r#""C:\Program Files\Notepad++\notepad++.exe" -multiInst"#,
                r"C:\Temp\1.md",
                r#"/d /s /c ""C:\Program Files\Notepad++\notepad++.exe" -multiInst "C:\Temp\1.md"""#,
            ),
        ];
        for (command, file, line) in cases {
            assert_eq!(shell_command_line(command, file), line);
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_editor_runs_through_cmd() {
        let dir = opencode_util::temp::tempdir().unwrap();
        // A batch file runs only through cmd; it rewrites the file at its quoted path, which has a space and an `&`.
        let script = dir.path().join("edit & go.cmd");
        std::fs::write(&script, "@echo edited> %1\r\n").unwrap();
        let file = dir.path().join("a b&c.md");
        std::fs::write(&file, "before").unwrap();
        let command = format!("\"{}\"", script.display());
        assert_eq!(run(&command, &file, dir.path()).unwrap().as_deref(), Some("edited\r\n"));
        assert_eq!(run("exit 3 &", &file, dir.path()), Err("Editor exited with code 3".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn the_editor_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = opencode_util::temp::tempdir().unwrap();
        let script = dir.path().join("editor");
        std::fs::write(&script, "#!/bin/sh\nmode=$(stat -c %a \"$1\")\necho \"$mode $(cat \"$1\")\" > \"$1\"\n")
            .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let edited = edit(script.to_str().unwrap(), "secret", dir.path()).unwrap();
        assert_eq!(edited.as_deref(), Some("600 secret\n"));
    }
}
