//! History and the stash keep images and videos as files, never as bytes (`persistablePrompt`, `prunePromptMedia` of
//! `packages/tui/src/prompt/history.tsx`). Everything here touches the disk; run it on a worker.

use std::borrow::Cow;
use std::fs;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};

use opencode_local::jsonl::server_file;
use serde_json::{Map, Value};

/// `promptMediaDirectory`: where history and the stash keep the images and videos they were given as bytes.
pub fn prompt_media_directory(state: &Path) -> PathBuf {
    state.join("prompt-media")
}

/// `promptServer`: the identity history and the stash record a server's files under: its URL's origin.
pub fn prompt_server(url: &url::Url) -> String {
    url.origin().ascii_serialization()
}

/// `persistablePrompt`: history and the stash never keep an image's or a video's bytes. One keeps its local file as a
/// `file://` uri, and one without a file gets one under `state` now. A server's own file keeps the server it came
/// from, `server` unless it was recalled from another. Writes the media files; run it off the UI thread.
pub fn persistable(prompt: &Value, state: &Path, server: &str) -> Value {
    persistable_view(prompt, state, server).into_owned()
}

pub(super) fn persistable_view<'a>(prompt: &'a Value, state: &Path, server: &str) -> Cow<'a, Value> {
    let Some(object) = prompt.as_object() else { return Cow::Borrowed(prompt) };
    let Some(files) = object.get("files").and_then(Value::as_array).filter(|files| !files.is_empty()) else {
        return Cow::Borrowed(prompt);
    };
    let directory = prompt_media_directory(state);
    let mut copy = None;
    for (at, file) in files.iter().enumerate() {
        let persisted = file.as_object().and_then(|file_map| {
            persisted_fields(file, &directory, server).map(|edits| copy_with_fields(file_map, edits))
        });
        if let Some(persisted) = persisted {
            let output = copy.get_or_insert_with(|| {
                let mut output = Vec::with_capacity(files.len());
                output.extend_from_slice(&files[..at]);
                output
            });
            output.push(persisted);
        } else if let Some(output) = &mut copy {
            output.push(file.clone());
        }
    }
    copy.map_or(Cow::Borrowed(prompt), |files| {
        Cow::Owned(copy_with_fields(object, [Some(("files", Value::Array(files)))]))
    })
}

/// Keep the original wrapper as well when there is nothing to change in its prompt.
pub(super) fn persistable_stash<'a>(entry: &'a Value, state: &Path, server: &str) -> Cow<'a, Value> {
    let Some(object) = entry.as_object() else { return Cow::Borrowed(entry) };
    let Some(prompt) = object.get("prompt") else { return Cow::Borrowed(entry) };
    match persistable_view(prompt, state, server) {
        Cow::Borrowed(_) => Cow::Borrowed(entry),
        Cow::Owned(prompt) => Cow::Owned(copy_with_fields(object, [Some(("prompt", prompt))])),
    }
}

type Field = Option<(&'static str, Value)>;

/// Work out which fields change using the existing payload, not a copy of the Base64 URI.
fn persisted_fields(file: &Value, directory: &Path, server: &str) -> Option<[Field; 2]> {
    if server_file(file) == Some(true) {
        return file
            .get("server")
            .is_none_or(Value::is_null)
            .then(|| [Some(("server", Value::String(server.to_owned()))), None]);
    }
    let (mime, base64) = media_data(file.get("uri")?.as_str()?)?;
    // A kept file pruned since the bytes were read back is written again from them.
    let gone = |path: &str| Path::new(path).parent() == Some(directory) && !Path::new(path).exists();
    let local = match file.get("path") {
        Some(Value::String(path)) if !gone(path) => Some(path.clone()),
        Some(Value::String(_) | Value::Null) | None => write_media(directory, base64, mime),
        Some(_) => None,
    }
    .filter(|path| !path.is_empty())?;
    let url = url::Url::from_file_path(&local).ok()?;
    Some([Some(("uri", Value::String(url.into()))), Some(("path", Value::String(local)))])
}

/// Replace existing fields in their original places and append new fields in edit order. Don't clone replaced data.
fn copy_with_fields<const N: usize>(object: &Map<String, Value>, mut edits: [Field; N]) -> Value {
    let mut copy: Map<_, _> = object
        .iter()
        .map(|(name, value)| {
            let edit = edits.iter_mut().find(|edit| edit.as_ref().is_some_and(|(key, _)| *key == name));
            let value = edit.and_then(Option::take).map_or_else(|| value.clone(), |(_, value)| value);
            (name.clone(), value)
        })
        .collect();
    for (name, value) in edits.into_iter().flatten() {
        copy.insert(name.to_owned(), value);
    }
    Value::Object(copy)
}

/// The type and base64 of a `data:video/...;base64,` or `data:image/...;base64,` URI.
fn media_data(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix("data:video/").or_else(|| uri.strip_prefix("data:image/"))?;
    let end = rest.find([';', ','])?;
    let payload = rest[end..].strip_prefix(";base64,")?;
    Some((&uri["data:".len().."data:video/".len() + end], payload))
}

/// `keptVideoExtension`: the extension a kept image's or video's file is named with, from which its type is read back.
pub fn kept_video_extension(mime: &str) -> String {
    let mime = mime.to_lowercase();
    let known = [
        (".avif", "image/avif"),
        (".gif", "image/gif"),
        (".jpeg", "image/jpeg"),
        (".m4v", "video/x-m4v"),
        (".mov", "video/quicktime"),
        (".mp4", "video/mp4"),
        (".png", "image/png"),
        (".svg", "image/svg+xml"),
        (".webp", "image/webp"),
    ];
    match known.iter().find(|(_, known)| *known == mime) {
        Some((extension, _)) => (*extension).to_owned(),
        None => {
            let kind = mime.split_once('/').map_or(mime.as_str(), |(_, kind)| kind);
            format!(
                ".{}",
                kind.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-')).collect::<String>()
            )
        }
    }
}

/// Named for its content and written once; a file that cannot be written keeps its bytes rather than being dropped.
fn write_media(directory: &Path, base64: &str, mime: &str) -> Option<String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(base64.trim()).ok()?;
    let file = directory.join(format!("{}{}", opencode_util::hash::sha256_hex(&bytes), kept_video_extension(mime)));
    if file.exists() {
        touch(&file);
        return Some(file.to_string_lossy().into_owned());
    }
    let temporary = directory.join(format!("{}.{}.tmp", file.file_name()?.to_string_lossy(), opencode_local::id::v4()));
    let written = fs::create_dir_all(directory)
        .and_then(|()| fs::write(&temporary, &bytes))
        .and_then(|()| fs::rename(&temporary, &file));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
        return None;
    }
    Some(file.to_string_lossy().into_owned())
}

/// `keepPromptMedia`: restarts the grace window of each kept file `prompt` names, for a prompt put back in the
/// composer: the entry it came from may have been the last to name them.
pub fn keep(prompt: &Value, state: &Path) {
    let files = prompt["files"].as_array().map(Vec::as_slice).unwrap_or_default();
    keep_paths(files.iter().filter_map(|file| file["path"].as_str()), state);
}

fn keep_paths<'a>(paths: impl Iterator<Item = &'a str>, state: &Path) {
    let directory = prompt_media_directory(state);
    for path in paths.map(Path::new) {
        if path.parent() == Some(directory.as_path()) {
            touch(path);
        }
    }
}

fn touch(path: &Path) {
    let _ = fs::File::options().write(true).open(path).and_then(|file| file.set_modified(std::time::SystemTime::now()));
}

/// Long enough for a draft in another window to reach history or the stash. Reusing a kept video restarts it.
const PROMPT_MEDIA_GRACE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// `prunePromptMedia`: deletes the kept media no history or stash entry names. A file is named for its content, so
/// its name in either file's text is a reference. A file written within the grace window may belong to another
/// window's draft and stays, and nothing is deleted when either file cannot be read.
pub fn prune_prompt_media(state: &Path, now: std::time::SystemTime) {
    let directory = prompt_media_directory(state);
    let Ok(entries) = fs::read_dir(&directory) else { return };
    let expired = |entry: &fs::DirEntry| {
        entry.metadata().is_ok_and(|info| {
            info.is_file()
                && info
                    .modified()
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
                    .is_some_and(|age| age >= PROMPT_MEDIA_GRACE)
        })
    };
    let mut candidates: Vec<_> = entries
        .flatten()
        .filter(&expired)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (entry, name)
        })
        .collect();
    // Only a filename containing a newline can match across journal lines.
    let line_safe = candidates.iter().all(|(_, name)| !name.contains('\n'));
    // A missing journal is empty; any other read failure keeps everything.
    for journal in ["prompt-history.jsonl", "prompt-stash.jsonl"] {
        if candidates.is_empty() {
            return;
        }
        match retain_unreferenced(&state.join(journal), &mut candidates, line_safe) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
    }
    // A file reused while the journals were being read may have restarted its grace window.
    for (entry, _) in candidates.into_iter().filter(|(entry, _)| expired(entry)) {
        let _ = fs::remove_file(entry.path());
    }
}

fn retain_unreferenced(
    journal: &Path,
    candidates: &mut Vec<(fs::DirEntry, String)>,
    line_safe: bool,
) -> io::Result<()> {
    if !line_safe {
        let text = fs::read_to_string(journal)?;
        candidates.retain(|(_, name)| !text.contains(name.as_str()));
        return Ok(());
    }
    const STREAM_AT_BYTES: u64 = 16 * 1024 * 1024;
    let mut file = fs::File::open(journal)?;
    if let Ok(info) = file.metadata()
        && info.len() < STREAM_AT_BYTES
    {
        // A single search over a small journal avoids per-line overhead.
        let mut text = String::with_capacity(info.len() as usize);
        file.read_to_string(&mut text)?;
        candidates.retain(|(_, name)| !text.contains(name.as_str()));
        return Ok(());
    }
    retain_unreferenced_lines(io::BufReader::new(file), candidates)
}

fn retain_unreferenced_lines<T>(mut reader: impl BufRead, candidates: &mut Vec<(T, String)>) -> io::Result<()> {
    const CHUNK_BYTES: usize = 64 * 1024;
    let mut chunk = String::new();
    let mut named = vec![false; candidates.len()];
    let mut unnamed = candidates.len();
    while unnamed != 0 {
        let mut eof = false;
        while chunk.len() < CHUNK_BYTES {
            if reader.read_line(&mut chunk)? == 0 {
                eof = true;
                break;
            }
        }
        if chunk.is_empty() {
            break;
        }
        for ((_, name), named) in candidates.iter().zip(&mut named) {
            if !*named && chunk.contains(name.as_str()) {
                *named = true;
                unnamed -= 1;
            }
        }
        if eof {
            break;
        }
        chunk.clear();
    }
    // Publish matches only after a complete read, or once all candidates are known to be referenced.
    let mut named = named.into_iter();
    candidates.retain(|_| !named.next().expect("one match flag per file"));
    Ok(())
}

/// Kept files a submit cannot send: a `file://` file with a local path that was not read again, or, on a remote server,
/// one history recorded from another server. They are left out, and named.
/// Without rich media `server` is `None`, and a recalled server file is sent as it is.
pub fn sendable(entry: &Value, local: bool, server: Option<&str>) -> (Value, Vec<String>) {
    let mut entry = entry.clone();
    let mut left = Vec::new();
    if let Some(files) = entry.get_mut("files").and_then(Value::as_array_mut) {
        files.retain(|file| keep_for_submit(file, local, server, &mut left));
    }
    (entry, left)
}

/// Project the wire files directly. The snapshot's text, pasted bodies and rejected files never need a copy.
pub(super) fn sendable_files(
    entry: &Value,
    local: bool,
    server: Option<&str>,
    kept: Option<&Path>,
) -> (Value, Vec<String>) {
    let mut left = Vec::new();
    let files = opencode_ui::prompt_input::attach::files_for_server_filtered(entry, local, kept, |file| {
        keep_for_submit(file, local, server, &mut left)
    });
    (files, left)
}

fn keep_for_submit(file: &Value, local: bool, server: Option<&str>, left: &mut Vec<String>) -> bool {
    let uri = file["uri"].as_str().unwrap_or_default();
    let path = file["path"].as_str().filter(|path| !path.is_empty());
    let foreign = !local && server.is_some_and(|server| file["server"].as_str().is_some_and(|origin| origin != server));
    if !uri.starts_with("file:") || !(path.is_some() || foreign) {
        return true;
    }
    let base = |text: &str| Path::new(text).file_name().map(|name| name.to_string_lossy().into_owned());
    let name = file["name"].as_str().map(str::to_owned).or_else(|| base(path.unwrap_or(uri)));
    left.push(name.unwrap_or_else(|| uri.to_owned()));
    false
}

/// Only the metadata the restore worker needs. The draft still owns all inline payloads.
pub(super) struct KeptFile {
    index: usize,
    path: String,
    uri: Option<String>,
}

pub(super) fn kept_files(prompt: &Value) -> Vec<KeptFile> {
    prompt["files"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let path = file["path"].as_str().filter(|path| !path.is_empty())?;
            let uri = file["uri"].as_str().filter(|uri| uri.starts_with("file:")).map(str::to_owned);
            Some(KeptFile { index, path: path.to_owned(), uri })
        })
        .collect()
}

impl KeptFile {
    pub(super) fn needs_read(&self) -> bool {
        self.uri.is_some()
    }
}

pub(super) fn restore_kept(files: Vec<KeptFile>, state: Option<&Path>) -> Vec<(usize, String, String)> {
    if let Some(state) = state {
        keep_paths(files.iter().map(|file| file.path.as_str()), state);
    }
    files
        .into_iter()
        .filter_map(|KeptFile { index, path, uri }| {
            let uri = uri?;
            let limit = opencode_ui::prompt_input::attach::MAX_LOCAL_ATTACHMENT_BYTES;
            let info = fs::metadata(&path).ok().filter(|info| info.is_file() && info.len() <= limit)?;
            let extension =
                Path::new(&path).extension().map(|ext| ext.to_string_lossy().to_lowercase()).unwrap_or_default();
            // The file's type when it is an image's or a video's, else a video type named for its extension.
            let typed = opencode_util::mime::mime_type(&path);
            let media = typed.starts_with("video/") || typed.starts_with("image/");
            let mime = if media { typed.to_owned() } else { format!("video/{extension}") };
            let data = kept_data_uri(Path::new(&path), &mime, info.len() as usize)?;
            Some((index, uri, data))
        })
        .collect()
}

fn kept_data_uri(path: &Path, mime: &str, len: usize) -> Option<String> {
    if len < 256 * 1024 {
        let bytes = fs::read(path).ok().filter(|bytes| bytes.len() == len)?;
        return Some(opencode_ui::prompt_input::attach::inline_data_uri(mime, &bytes));
    }
    encode_kept_file(fs::File::open(path).ok()?, mime, len)
}

#[cold]
fn encode_kept_file(mut file: impl io::Read, mime: &str, len: usize) -> Option<String> {
    use base64::Engine as _;

    // Only the final block can add padding, so the chunks form one compact encoding.
    const CHUNK: usize = 48 * 1024;
    let prefix = "data:".len() + mime.len() + ";base64,".len();
    let mut data = String::with_capacity(base64::encoded_len(len, true)?.checked_add(prefix)?);
    data.push_str("data:");
    data.push_str(mime);
    data.push_str(";base64,");
    let mut scratch = [0; CHUNK];
    let mut remaining = len;
    let encoder = base64::engine::general_purpose::STANDARD;
    while remaining != 0 {
        let count = remaining.min(CHUNK);
        file.read_exact(&mut scratch[..count]).ok()?;
        encoder.encode_string(&scratch[..count], &mut data);
        remaining -= count;
    }
    // As before, the file must still have the exact length reported by metadata.
    match file.read_exact(&mut scratch[..1]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Some(data),
        _ => None,
    }
}

/// `readKeptAttachments`: the bytes of each kept `file://` file with a local path, as `data:` URIs by index; the
/// files that cannot be read within the attachment limit are left out.
pub fn read_kept(prompt: &Value) -> Vec<(usize, String, String)> {
    restore_kept(kept_files(prompt), None)
}

/// Puts what [`read_kept`] read into `prompt`, in each file that still has the uri it was read for; whether any.
pub fn put_kept(prompt: &mut Value, read: Vec<(usize, String, String)>) -> bool {
    let mut changed = false;
    for (index, uri, data) in read {
        let file = prompt.get_mut("files").and_then(Value::as_array_mut).and_then(|files| files.get_mut(index));
        if let Some(file) = file.filter(|file| file["uri"].as_str() == Some(uri.as_str())) {
            file["uri"] = Value::String(data);
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn journal_chunks_keep_references_and_do_not_commit_on_read_error() {
        use std::io::{Cursor, ErrorKind};

        let entries = vec![(0, "видимое.png".to_owned()), (1, "late.png".to_owned()), (2, "unused.png".to_owned())];
        let prefix = format!("{}\r\nвидимое.png\n", "p".repeat(70 * 1024));
        let complete = format!("{prefix}late.png");
        let mut candidates = entries.clone();
        super::retain_unreferenced_lines(Cursor::new(complete), &mut candidates).unwrap();
        assert_eq!(candidates, &entries[2..]);

        let mut invalid = prefix.into_bytes();
        invalid.extend_from_slice(b"\xff\n");
        let mut candidates = entries.clone();
        assert_eq!(
            super::retain_unreferenced_lines(Cursor::new(invalid), &mut candidates).unwrap_err().kind(),
            ErrorKind::InvalidData,
        );
        assert_eq!(candidates, entries);
    }

    #[test]
    fn wire_files_keep_the_old_projection_and_warning_order() {
        use opencode_ui::prompt_input::attach::files_for_server;
        use std::path::Path;

        let entry = json!({"text": "draft", "files": [
            {"uri": "file:///doc/a.png", "path": "/doc/a.png", "name": "a.png"},
            {"uri": "data:image/png;base64,AA==", "path": "/kept/b.png", "name": "b.png"},
            {"uri": "data:image/png;base64,Ag==", "path": "/doc/c.png", "name": "c.png"},
            {"uri": "file:///upload/d.png", "server": "https://other.example"},
        ]});
        let kept = Some(Path::new("/kept"));
        for (local, origin) in [(true, None), (false, None), (false, Some("https://same.example"))] {
            let (previous, names) = super::sendable(&entry, local, origin);
            let (files, dropped) = super::sendable_files(&entry, local, origin, kept);
            assert_eq!(
                serde_json::to_vec(&files).unwrap(),
                serde_json::to_vec(&files_for_server(&previous, local, kept)).unwrap()
            );
            assert_eq!(dropped, names);
        }
    }

    /// A pasted image goes to history as its file and reads back; once pruned, a submit leaves it out by name.
    #[test]
    fn a_kept_image_reads_back_until_its_file_is_gone() {
        let state = opencode_util::temp::tempdir().unwrap();
        let prompt =
            json!({"text": "x", "pasted": [], "files": [{"uri": "data:image/png;base64,iVBO", "name": "a.png"}]});
        let kept = super::persistable_view(&prompt, state.path(), "");
        assert!(kept["files"][0]["uri"].as_str().unwrap().starts_with("file:"));
        assert_eq!(super::read_kept(&kept)[0].2, "data:image/png;base64,iVBO");
        std::fs::remove_file(kept["files"][0]["path"].as_str().unwrap()).unwrap();
        assert!(super::read_kept(&kept).is_empty());
        assert_eq!(super::sendable(&kept, true, None).1, ["a.png"]);
    }

    #[test]
    fn restoring_large_kept_media_matches_inline_encoding_and_rejects_length_changes() {
        let state = opencode_util::temp::tempdir().unwrap();
        let path = state.path().join("clip.mp4");
        for len in [256 * 1024 - 1, 256 * 1024, 256 * 1024 + 1, 6 * 48 * 1024 + 1] {
            let bytes: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &bytes).unwrap();
            let prompt = json!({"files": [{"uri": "file:///clip.mp4", "path": path}]});
            let old = opencode_ui::prompt_input::attach::inline_data_uri("video/mp4", &bytes);
            assert_eq!(super::read_kept(&prompt), [(0, "file:///clip.mp4".to_owned(), old)]);
            assert!(super::kept_data_uri(&path, "video/mp4", len + 1).is_none());
            assert!(super::kept_data_uri(&path, "video/mp4", len - 1).is_none());
        }
    }

    #[test]
    fn pruning_checks_both_journals_before_removing_an_expired_file() {
        use std::fs;
        use std::time::{Duration, SystemTime};

        let state = opencode_util::temp::tempdir().unwrap();
        let media = super::prompt_media_directory(state.path());
        fs::create_dir(&media).unwrap();
        let now = SystemTime::now();
        for name in ["from-history.png", "from-stash.png", "unused.png", "fresh.png"] {
            let file = fs::File::create(media.join(name)).unwrap();
            if name != "fresh.png" {
                file.set_modified(now - Duration::from_secs(2 * 86400)).unwrap();
            }
        }
        let history = state.path().join("prompt-history.jsonl");
        let stash = state.path().join("prompt-stash.jsonl");
        fs::write(&history, b"{\"text\":\"from-history.png\"}\n").unwrap();
        fs::write(&stash, [0xFF]).unwrap();
        super::prune_prompt_media(state.path(), now);
        assert!(media.join("unused.png").exists());

        fs::write(&stash, b"{\"text\":\"from-stash.png\"}\n").unwrap();
        super::prune_prompt_media(state.path(), now);
        for name in ["from-history.png", "from-stash.png", "fresh.png"] {
            assert!(media.join(name).exists(), "{name}");
        }
        assert!(!media.join("unused.png").exists());
    }

    /// A read that lands after its prompt left the composer finds no file to put its bytes in.
    #[test]
    fn a_kept_read_after_its_prompt_left_changes_nothing() {
        let mut cleared = json!({ "text": "", "files": [] });
        let read = vec![(0, "file:///s/a.png".to_owned(), "data:image/png;base64,iVBO".to_owned())];
        assert!(!super::put_kept(&mut cleared, read));
    }

    #[test]
    fn unchanged_persistence_borrows_the_prompt_and_stash_record() {
        let state = opencode_util::temp::tempdir().unwrap();
        let prompt = json!({"text": "draft", "pasted": [{"text": "x".repeat(4096)}], "files": [
            {"uri":"file:///already-named.png", "server":"https://worker.example"},
            {"uri":"data:image/png;base64,!"}, null, {"uri":42}
        ]});
        let projected = super::persistable_view(&prompt, state.path(), "https://fixture.example");
        assert!(std::ptr::eq(projected.as_ref(), &prompt));
        let stash = json!({"timestamp":12,"prompt":prompt,"unknown":[false]});
        let projected = super::persistable_stash(&stash, state.path(), "https://fixture.example");
        assert!(std::ptr::eq(projected.as_ref(), &stash));
        assert!(!state.path().join("prompt-media").exists());
    }
}
