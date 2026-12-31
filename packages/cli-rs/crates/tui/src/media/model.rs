//! The media model (`packages/tui/src/component/media/model.ts`): the images and videos a session shows, and how
//! the viewer names them.

use std::borrow::Cow;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use opencode_api::generated::{
    LocationRef, PromptFileAttachment, PromptFileSource, SessionInboxInfo, SessionMessageAssistantContentItem,
    SessionMessageAssistantTool, SessionMessageInfo, SessionMessageUser, ToolContent, ToolFileContent,
};
use opencode_ui::tool_info::tool_display_content;
use opencode_util::path::Flavor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Other,
}

impl MediaKind {
    /// `KIND_NAMES`.
    fn name(self) -> &'static str {
        match self {
            Self::Image => "Image",
            Self::Video => "Video",
            Self::Other => "File",
        }
    }

    /// The kind as the tile label writes it: `image`, `video` or `other`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaItem {
    /// Stable for the same message and position, so a clicked item can be found again in a collected gallery.
    pub id: String,
    pub kind: MediaKind,
    pub mime: String,
    /// A `data:` URI, a `media:<hash>` ref, a [`lazy_uri`], or a `file://` URL of a file on the server's machine.
    /// Shared: a `data:` URI holds the whole file, and the strip, its tiles, the gallery and the viewer all keep the item.
    pub uri: std::sync::Arc<str>,
    pub name: Option<String>,
    /// An absolute path on this terminal's machine, such as a composer draft's file. Preferred when it exists.
    pub path: Option<String>,
    /// The `file://` URL of the file on the server's machine that a sent attachment's `uri` holds a copy of.
    pub source: Option<String>,
    /// The Location a `file://` uri lies in, so a remote server can still read it.
    pub location: Option<LocationRef>,
}

/// `MEDIA_EXTENSIONS`.
pub const MEDIA_EXTENSIONS: &[(&str, &str)] = &[
    (".gif", "image/gif"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".png", "image/png"),
    (".webp", "image/webp"),
    (".mp4", "video/mp4"),
    (".mov", "video/quicktime"),
    (".m4v", "video/x-m4v"),
];

/// The video types `<video>` opens: MP4, MOV and M4V.
const PLAYABLE: &[&str] = &["video/mp4", "video/quicktime", "video/x-m4v"];

/// `mediaMime`: the type of a name's extension, in the flavor of its paths.
pub fn media_mime(name: &str, flavor: Flavor) -> Option<&'static str> {
    let extension = extension(flavor.basename(name))?.to_lowercase();
    MEDIA_EXTENSIONS.iter().find(|(known, _)| *known == extension).map(|(_, mime)| *mime)
}

/// `path.extname`: from the last `.` of the base name that is not its first character.
fn extension(base: &str) -> Option<&str> {
    let dot = base.rfind('.').filter(|dot| *dot > 0)?;
    Some(&base[dot..])
}

/// `mediaKind`: the kind from the mime type, or from the name's extension when it is missing or generic.
pub fn media_kind(mime: &str, name: Option<&str>) -> MediaKind {
    let mime = mime.to_lowercase();
    if mime.starts_with("image/") {
        return MediaKind::Image;
    }
    if mime.starts_with("video/") {
        return MediaKind::Video;
    }
    if !mime.is_empty() && mime != "application/octet-stream" {
        return MediaKind::Other;
    }
    name.and_then(|name| media_mime(name, Flavor::NATIVE)).map_or(MediaKind::Other, |mime| media_kind(mime, None))
}

/// `isPlayableVideo`: whether `<video>` can open the container. The codec inside is only known once it opens.
pub fn is_playable_video(item: &MediaItem) -> bool {
    let named = item.path.as_deref().or(item.name.as_deref()).unwrap_or_default();
    item.kind == MediaKind::Video
        && [Some(item.mime.to_lowercase().as_str()), media_mime(named, Flavor::NATIVE)]
            .iter()
            .any(|mime| mime.is_some_and(|mime| PLAYABLE.contains(&mime)))
}

/// `collectSessionMedia` for one message: user attachments, tool file content, and the image of a finished image
/// generation notice. `location` is the session's; on a remote server, a generated image outside it is out of reach.
pub fn message_media(
    message: &SessionMessageInfo,
    location: Option<&LocationRef>,
    local_server: bool,
) -> Vec<MediaItem> {
    project_message_media(message, location, local_server, None)
}

/// The gallery's admission test without building an item or copying an
/// inline URI. Deduplication cannot remove the first admitted attachment:
/// a duplicate has the same MIME and name used to decide its media kind.
pub(super) fn message_has_media(
    message: &SessionMessageInfo,
    location: Option<&LocationRef>,
    local_server: bool,
) -> bool {
    match message {
        SessionMessageInfo::User(user) => user.files.as_deref().unwrap_or_default().iter().any(|file| {
            media_kind(&file.mime, file.name.as_deref()) != MediaKind::Other
        }),
        SessionMessageInfo::Assistant(assistant) => assistant.content.iter().any(|part| {
            let SessionMessageAssistantContentItem::Tool(tool) = part else { return false };
            tool_display_content(&tool.state).iter().filter_map(display_tool_file).any(|file| {
                media_kind(&file.mime, file.name.as_ref().and_then(Option::as_deref)) != MediaKind::Other
            })
        }),
        SessionMessageInfo::Synthetic(synthetic) => {
            generated(&synthetic.id.0, &synthetic.text, synthetic.metadata.as_ref(), location, local_server).is_some()
        }
        _ => false,
    }
}

pub(super) fn archived_message_media(
    message: &SessionMessageInfo,
    location: Option<&LocationRef>,
    local_server: bool,
    session: &str,
) -> Vec<MediaItem> {
    project_message_media(message, location, local_server, Some(session))
}

fn project_message_media(
    message: &SessionMessageInfo,
    location: Option<&LocationRef>,
    local_server: bool,
    archive: Option<&str>,
) -> Vec<MediaItem> {
    match message {
        SessionMessageInfo::User(user) => user_files::<false>(&user.id.0, user.files.as_deref(), archive, &[]),
        SessionMessageInfo::Assistant(assistant) => assistant
            .content
            .iter()
            .flat_map(|part| match part {
                SessionMessageAssistantContentItem::Tool(tool) => match archive {
                    Some(_) => project_tool_media(&assistant.id.0, tool, &[], archive),
                    None => tool_media(&assistant.id.0, tool),
                },
                _ => Vec::new(),
            })
            .collect(),
        SessionMessageInfo::Synthetic(synthetic) => {
            generated(&synthetic.id.0, &synthetic.text, synthetic.metadata.as_ref(), location, local_server)
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Pending entries and transcript rows use the same media projection. Do not
/// materialize a transcript row just to read its attachments or notice.
pub(super) fn pending_media(
    item: &SessionInboxInfo,
    location: Option<&LocationRef>,
    local_server: bool,
) -> Option<Vec<MediaItem>> {
    Some(match item {
        SessionInboxInfo::User(user) => user_files::<false>(&user.id.0, user.payload.files.as_deref(), None, &[]),
        SessionInboxInfo::Synthetic(synthetic) => generated(
            &synthetic.id.0,
            &synthetic.payload.text,
            synthetic.payload.metadata.as_ref(),
            location,
            local_server,
        )
        .into_iter()
        .collect(),
        _ => return None,
    })
}

/// A user message's attachments, each visible image once.
pub fn user_media(user: &SessionMessageUser) -> Vec<MediaItem> {
    user_files::<false>(&user.id.0, user.files.as_deref(), None, &[])
}

/// Share only exactly unchanged attachment bytes; metadata and item IDs
/// come from the current message, not from an old strip.
pub(crate) fn user_media_reusing(user: &SessionMessageUser, prior: &[MediaItem]) -> Vec<MediaItem> {
    user_files::<true>(&user.id.0, user.files.as_deref(), None, prior)
}

fn user_files<const REUSE: bool>(
    id: &str,
    files: Option<&[PromptFileAttachment]>,
    archive: Option<&str>,
    prior: &[MediaItem],
) -> Vec<MediaItem> {
    let mut prior = prior.iter();
    visible_files(files.unwrap_or_default())
        .filter_map(|(index, file)| {
            item(&file.mime, file.name.as_deref(), || {
                let source = match &file.source {
                    PromptFileSource::Uri(source) if has_file_scheme(&source.uri) => Some(source.uri.clone()),
                    _ => None,
                };
                let uri = if REUSE
                    && let Some(previous) = prior.next()
                    && archive.is_none()
                    && matches_attachment_uri(&previous.uri, file)
                {
                    Arc::clone(&previous.uri)
                } else {
                    let uri = attachment_uri(file);
                    archive.and_then(|session| archived_uri(session, &uri)).unwrap_or_else(|| uri.into())
                };
                (format!("{id}:file:{index}"), uri, source)
            })
        })
        .collect()
}

/// The images and videos a tool call returned.
pub fn tool_media(message: &str, tool: &SessionMessageAssistantTool) -> Vec<MediaItem> {
    tool_media_reusing(message, tool, &[])
}

/// The mounted strip can keep identical bytes without giving up its own item IDs or metadata.
pub(crate) fn tool_media_reusing(
    message: &str,
    tool: &SessionMessageAssistantTool,
    prior: &[MediaItem],
) -> Vec<MediaItem> {
    project_tool_media(message, tool, prior, None)
}

fn project_tool_media(
    message: &str,
    tool: &SessionMessageAssistantTool,
    prior: &[MediaItem],
    archive: Option<&str>,
) -> Vec<MediaItem> {
    let mut prior = prior.iter();
    tool_display_content(&tool.state)
        .iter()
        .enumerate()
        .filter_map(|(index, content)| {
            let file = display_tool_file(content)?;
            item(&file.mime, file.name.as_ref().and_then(Option::as_deref), || {
                let uri = prior.next().filter(|last| last.uri.as_ref() == file.uri.as_str()).map_or_else(
                    || {
                        archive
                            .and_then(|session| archived_uri(session, &file.uri))
                            .unwrap_or_else(|| Arc::from(file.uri.as_str()))
                    },
                    |last| Arc::clone(&last.uri),
                );
                (format!("{message}:tool:{}:{index}", tool.id), uri, None)
            })
        })
        .collect()
}

/// Decode directly from the source, before creating an owned display URI.
pub(super) fn archived_uri(session: &str, uri: &str) -> Option<Arc<str>> {
    Some(format!("lazy:{session}:{}", data_uri_sha256(uri)?).into())
}

/// Both the gallery and inline file recovery exclude placeholders whose payload was dropped.
pub(super) fn display_tool_file(content: &ToolContent) -> Option<&ToolFileContent> {
    match content {
        ToolContent::File(file)
            if (file.uri.starts_with("data:") && !file.uri.ends_with(',')) || media_hash(&file.uri).is_some() =>
        {
            Some(file)
        }
        _ => None,
    }
}

fn generated(
    id: &str,
    text: &str,
    metadata: Option<&IndexMap<String, serde_json::Value>>,
    location: Option<&LocationRef>,
    local_server: bool,
) -> Option<MediaItem> {
    let metadata = metadata?;
    if !matches!(metadata.get("source")?.as_str()?, "generate_image" | "experimental_image_generate")
        || metadata.get("state")?.as_str()? != "completed"
    {
        return None;
    }
    // The metadata's path lacks the extension; the notice names the saved file, a POSIX or Windows server path.
    let file = saved_image(text)?;
    let flavor = Flavor::of(file);
    if !(file.starts_with('/') || flavor == Flavor::Windows && !file.starts_with("\\\\")) {
        return None;
    }
    if !local_server && location.is_none_or(|location| location_path(file, &location.directory.0).is_none()) {
        return None;
    }
    Some(MediaItem {
        id: format!("{id}:generated"),
        kind: MediaKind::Image,
        mime: media_mime(file, flavor).unwrap_or("image/png").to_owned(),
        uri: file_url(file).into(),
        name: Some(flavor.basename(file).to_owned()),
        path: None,
        source: None,
        location: location.cloned(),
    })
}

/// The file of `Saved image: <file> (<size>).`, as the greedy `/Saved image: (.+) \(([^()\r\n]+)\)\./` reads it.
fn saved_image(text: &str) -> Option<&str> {
    let start = text.find("Saved image: ")? + "Saved image: ".len();
    let line = text[start..].split(['\r', '\n']).next()?;
    line.rmatch_indices(" (").find_map(|(open, _)| {
        let rest = &line[open + 2..];
        let close = rest.find(['(', ')'])?;
        (open > 0 && close > 0 && rest[close..].starts_with(").")).then(|| &line[..open])
    })
}

/// Where an attachment's bytes are: its `media:` ref, as a read with refs leaves a stored file, else its inline bytes
/// as a `data:` URI.
pub(crate) fn attachment_uri(file: &PromptFileAttachment) -> String {
    match media_hash(&file.data.0) {
        Some(_) => file.data.0.clone(),
        None => format!("data:{};base64,{}", file.mime, file.data.0),
    }
}

/// Compare the same URI that attachment_uri would build, without copying
/// its potentially large inline payload.
pub(crate) fn matches_attachment_uri(uri: &str, file: &PromptFileAttachment) -> bool {
    let data = file.data.0.as_str();
    if media_hash(data).is_some() {
        return uri == data;
    }
    uri.strip_prefix("data:")
        .and_then(|rest| rest.strip_prefix(file.mime.as_str()))
        .and_then(|rest| rest.strip_prefix(";base64,"))
        .is_some_and(|payload| payload == data)
}

/// `deduplicateVisibleImages` over a user message's files, with each file's original index.
pub fn visible_files(files: &[PromptFileAttachment]) -> impl Iterator<Item = (usize, &PromptFileAttachment)> {
    AttachmentDisplay::Gallery.files(files)
}

#[derive(Clone, Copy)]
pub(crate) enum AttachmentDisplay {
    Gallery,
    Images,
}

impl AttachmentDisplay {
    pub(crate) fn files(self, files: &[PromptFileAttachment]) -> impl Iterator<Item = (usize, &PromptFileAttachment)> {
        let mut seen = Vec::new();
        files.iter().enumerate().filter(move |(_, file)| {
            if !file.mime.starts_with("image/") {
                return matches!(self, Self::Gallery);
            }
            let Some(mention) = &file.mention else { return true };
            // The older image strip also deduplicates empty mentions; the gallery does not.
            if !matches!(file.source, PromptFileSource::Inline(_))
                || (mention.text.is_empty() && matches!(self, Self::Gallery))
            {
                return true;
            }
            let key = (&file.mime, &file.name, &file.description, &mention.text, &file.data.0);
            if seen.contains(&key) {
                return false;
            }
            seen.push(key);
            true
        })
    }
}

/// Only build the display URI after admission. Non-media attachments can carry large inline payloads.
fn item(
    mime: &str,
    name: Option<&str>,
    build: impl FnOnce() -> (String, std::sync::Arc<str>, Option<String>),
) -> Option<MediaItem> {
    let kind = media_kind(mime, name);
    (kind != MediaKind::Other).then(|| {
        let (id, uri, source) = build();
        MediaItem {
            id,
            kind,
            mime: mime.to_owned(),
            uri,
            name: name.map(str::to_owned),
            path: None,
            source,
            location: None,
        }
    })
}

/// `MentionedFiles`: what checks the videos a finished reply names.
pub struct Mentioned<'a> {
    /// This machine's home directory, for `~/` paths, when the server runs here.
    pub home: Option<&'a str>,
    /// Whether a server file exists. Asking may start a check.
    pub exists: &'a dyn Fn(&str, &LocationRef) -> bool,
}

/// The existing videos a finished reply's text parts name, each file once at its first mention, with ids
/// `<message>:text:<part>:<mention>`.
pub fn reply_media(
    message: &opencode_api::generated::SessionMessageAssistant,
    location: &LocationRef,
    mentioned: &Mentioned<'_>,
) -> Vec<MediaItem> {
    reply_media_selected(message, location, mentioned, None)
}

/// Build only the text row’s media; first mentions and checks are still reply-wide.
pub(crate) fn reply_media_for_part(
    message: &opencode_api::generated::SessionMessageAssistant,
    location: &LocationRef,
    mentioned: &Mentioned<'_>,
    ordinal: usize,
) -> Vec<MediaItem> {
    reply_media_selected(message, location, mentioned, Some(ordinal))
}

fn reply_media_selected(
    message: &opencode_api::generated::SessionMessageAssistant,
    location: &LocationRef,
    mentioned: &Mentioned<'_>,
    ordinal: Option<usize>,
) -> Vec<MediaItem> {
    let mut items = Vec::new();
    visit_reply_videos(message, location, mentioned.home, |part, index, file, mime| {
        if (mentioned.exists)(file, location) && ordinal.is_none_or(|ordinal| ordinal == part) {
            items.push(reply_video_item(message.id.as_str(), location, part, index, file, mime));
        }
    });
    items
}

/// The unique first mentions, in the same order and with the same original part/index
/// used by the live row. Archive readers can retain these paths across asynchronous checks
/// instead of retaining and parsing the full reply again.
pub(super) fn visit_reply_videos(
    message: &opencode_api::generated::SessionMessageAssistant,
    location: &LocationRef,
    home: Option<&str>,
    mut visit: impl FnMut(usize, usize, &str, &'static str),
) {
    if message.time.completed.is_none() {
        return;
    }
    let mut named = std::collections::HashSet::new();
    let texts = message.content.iter().filter_map(|part| match part {
        SessionMessageAssistantContentItem::Text(text) => Some(text),
        _ => None,
    });
    for (part, text) in texts.enumerate() {
        for (index, (file, mime)) in mentioned_videos(&text.text, &location.directory.0, home).into_iter().enumerate() {
            if named.contains(&file) {
                continue;
            }
            visit(part, index, &file, mime);
            named.insert(file);
        }
    }
}

pub(super) fn reply_video_item(
    message: &str,
    location: &LocationRef,
    part: usize,
    index: usize,
    file: &str,
    mime: &str,
) -> MediaItem {
    MediaItem {
        id: format!("{message}:text:{part}:{index}"),
        kind: MediaKind::Video,
        mime: mime.to_owned(),
        uri: file_url(file).into(),
        name: Some(Flavor::of(file).basename(file).to_owned()),
        path: None,
        source: None,
        location: Some(location.clone()),
    }
}

/// `mentionedVideos`: the playable videos `text` names, deduplicated with the first mention first, as server paths in
/// the flavor of `directory`: absolute paths, `file://` URLs, `~/` paths given `home`, and paths relative to
/// `directory`. Most replies name no video, and only the lines that do are scanned.
pub fn mentioned_videos(text: &str, directory: &str, home: Option<&str>) -> Vec<(String, &'static str)> {
    let flavor = Flavor::of(directory);
    let mut files = IndexSet::new();
    let visit_line = |line| {
        visit_mentions(line, |mention| {
            let Some(file) = mention_path(mention, flavor, home) else { return };
            let file = flavor.resolve(&[directory, &file]);
            // A UNC path, as in a session under `\\wsl.localhost`, has no file URL this terminal reads.
            if file.starts_with("\\\\") {
                return;
            }
            if let Some(mime) = media_mime(&file, flavor).filter(|mime| PLAYABLE.contains(mime)) {
                files.insert((file, mime));
            }
        });
    };
    // Keep short replies on the simple line iterator; for longer output
    // bypass line splitting where there are no candidate extensions.
    if text.len() < 512 {
        text.split('\n')
            .filter(|line| line.match_indices('.').any(|(dot, _)| video_extension_at(line.as_bytes(), dot)))
            .for_each(visit_line);
    } else {
        video_lines(text).for_each(visit_line);
    }
    files.into_iter().collect()
}

/// `PLAYABLE_EXTENSION`: `.mp4`, `.mov` or `.m4v` anywhere in a line, in any case.
fn video_lines(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let bytes = text.as_bytes();
        // Most lines have no playable suffix. Search the continuous source
        // for candidate dots, and find line bounds only after a hit.
        let dot = first_video_dot(bytes)?;
        let start = memchr::memrchr(b'\n', &bytes[..dot]).map_or(0, |n| n + 1);
        let end = memchr::memchr(b'\n', &bytes[dot + 4..]).map_or(text.len(), |n| dot + 4 + n);
        let line = &text[start..end];
        // Advance past this line even if it has more candidate suffixes.
        text = text.get(end + 1..).unwrap_or_default();
        Some(line)
    })
}

fn first_video_dot(bytes: &[u8]) -> Option<usize> {
    let mut dots = memchr::memchr_iter(b'.', bytes);
    if bytes.len() >= 2_048 {
        let mut last = 0;
        for _ in 0..12 {
            last = dots.next()?;
            if video_extension_at(bytes, last) {
                return Some(last);
            }
        }
        // Code and command output can have enough path/version separators for
        // per-dot scanning to dominate. Plain long prose keeps the sparse path.
        if last < 256 {
            let start = last + 1;
            return dense_video_dot(&bytes[start..]).map(|dot| start + dot);
        }
    }
    dots.find(|&dot| video_extension_at(bytes, dot))
}

// Case-fold only letters: a control byte must never match a digit.
#[inline]
fn video_suffix(first: u8, second: u8, third: u8) -> bool {
    let letter = second | 0x20;
    (first | 0x20 == b'm')
        & (((letter == b'p') & (third == b'4')) | (((letter == b'o') | (second == b'4')) & (third | 0x20 == b'v')))
}

fn video_extension_at(bytes: &[u8], dot: usize) -> bool {
    bytes
        .get(dot + 1..dot + 4)
        .is_some_and(|extension| [b"mp4", b"mov", b"m4v"].iter().any(|known| extension.eq_ignore_ascii_case(*known)))
}

/// Check the same four bytes at once in overlapping lanes. Only a matching
/// block needs a scalar pass to find its first matching dot.
#[inline(never)]
fn dense_video_dot(bytes: &[u8]) -> Option<usize> {
    const BLOCK: usize = 64;
    let starts = bytes.len().checked_sub(3)?;
    let (dots, _) = bytes[..starts].as_chunks::<BLOCK>();
    let (first, _) = bytes[1..starts + 1].as_chunks::<BLOCK>();
    let (second, _) = bytes[2..starts + 2].as_chunks::<BLOCK>();
    let (third, _) = bytes[3..].as_chunks::<BLOCK>();
    let mut sparse = false;
    for (index, (((dots, first), second), third)) in dots.iter().zip(first).zip(second).zip(third).enumerate() {
        let dots_here = dots.iter().fold(0u8, |count, &byte| count + u8::from(byte == b'.'));
        if dots_here < 3 && sparse {
            // A technical introduction may turn back into ordinary prose. Don't
            // keep walking that suffix a block at a time after density drops.
            return sparse_video_dot(bytes, index * BLOCK);
        }
        sparse = dots_here < 3;
        if dots_here == 0 {
            continue;
        }
        let matching = |at: usize| (dots[at] == b'.') & video_suffix(first[at], second[at], third[at]);
        if (0..BLOCK).fold(false, |any, at| any | matching(at)) {
            return (0..BLOCK).find(|&at| matching(at)).map(|at| index * BLOCK + at);
        }
    }
    sparse_video_dot(bytes, dots.len() * BLOCK)
}

#[inline(never)]
fn sparse_video_dot(bytes: &[u8], start: usize) -> Option<usize> {
    // Keep all repeated tests relative to the slice; restore the absolute
    // offset only if the unchanged sparse matcher returns a valid extension.
    let suffix = &bytes[start..];
    memchr::memchr_iter(b'.', suffix).find(|&at| video_extension_at(suffix, at)).map(|at| start + at)
}

#[cfg(test)]
#[test]
fn video_candidates_yield_complete_lines_in_order_once() {
    let text = "no.\nnot a split.mp\n4\n'日本語 a.Mp4' and b.MoV\r\nclip.m4V\nendswith.mp";
    assert_eq!(video_lines(text).collect::<Vec<_>>(), ["'日本語 a.Mp4' and b.MoV\r", "clip.m4V"]);
    assert_eq!(video_lines("last clip.MOV").collect::<Vec<_>>(), ["last clip.MOV"]);
    assert_eq!(video_lines("split.M\nov\n no extension.").next(), None);
}

#[cfg(test)]
#[test]
fn dense_video_candidate_windows_keep_digits_and_line_boundaries_exact() {
    for padding in [0, 1, 2, 3, 60, 61, 62, 63, 64, 65, 127, 128, 129, 1023, 1024] {
        let plain = ".".repeat(12) + &"a".repeat(padding);
        for suffix in [".MP4", ".m4V", ".MoV", ".mP\u{14}", ".M\u{14}V", ".m\np4", ".mo"] {
            let text = format!("{plain}{suffix}\r\n{}\nclip.MoV and ref.Mp4", " no video ".repeat(240));
            let expected = text
                .split('\n')
                .filter(|line| line.match_indices('.').any(|(dot, _)| video_extension_at(line.as_bytes(), dot)))
                .collect::<Vec<_>>();
            assert_eq!(video_lines(&text).collect::<Vec<_>>(), expected);
        }
    }
}

#[cfg(test)]
#[test]
fn falling_density_still_scans_candidates_in_and_after_the_fallback_block() {
    for offset in [63, 64, 125, 126, 127, 128, 129, 255, 256, 2049] {
        let text = format!("............{}clip.mp4 thread\n{}", "x".repeat(offset), "plain prose ".repeat(600));
        let lines = video_lines(&text).collect::<Vec<_>>();
        assert_eq!(lines, [&text[..text.find('\n').unwrap()]]);
    }
}

/// JavaScript's `\s` under the `u` flag.
fn js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}')
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// `[\p{L}\p{N}_]`.
fn word_char(c: char) -> bool {
    static WORD: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^[\p{L}\p{N}_]$").expect("a valid class"));
    c == '_' || c.is_ascii_alphanumeric() || (!c.is_ascii() && WORD.is_match(c.encode_utf8(&mut [0; 4])))
}

/// A word's delimiters: whitespace, quotes, backticks, parens, brackets and angle brackets.
fn delimiter(c: char) -> bool {
    js_space(c) || matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>')
}

/// `MENTION` at `at`: a backtick span, a quoted span, a link's target, or a word. Returns the match's end and the
/// mention: `Ok` for a span or word, `Err` for a link target, with its title stripped unless in angle brackets.
fn mention_at(line: &str, at: usize) -> Option<(usize, Result<&str, &str>)> {
    let c = line.as_bytes()[at];
    if c == b'`' {
        let body = &line[at + 1..];
        if let Some(close) = body.find(['`', '\n']).filter(|&i| i > 0 && body.as_bytes()[i] == b'`') {
            return Some((at + close + 2, Ok(&body[..close])));
        }
    }
    if matches!(c, b'"' | b'\'') && line[..at].chars().next_back().is_none_or(|prev| !word_char(prev)) {
        let body = &line[at + 1..];
        if let Some(close) = body.find([char::from(c), '\n']).filter(|&i| i > 0 && body.as_bytes()[i] == c)
            && body[close + 1..].chars().next().is_none_or(|next| !word_char(next))
        {
            return Some((at + close + 2, Ok(&body[..close])));
        }
    }
    if c == b'[' {
        let label = &line[at + 1..];
        if let Some(close) = label.find(['[', ']', '\n']).filter(|&i| label[i..].starts_with("]("))
            && let Some((end, target, angle)) = link_target(line, at + close + 3)
        {
            return Some((end, Err(if angle { target } else { strip_title(target) })));
        }
    }
    word_at(line, at).map(|(end, word)| (end, Ok(word)))
}

/// A link's target after its `(`: `<target>)`, else a target with single-level parens, then `)`; whether it was in angle
/// brackets.
fn link_target(line: &str, from: usize) -> Option<(usize, &str, bool)> {
    if let Some(body) = line[from..].strip_prefix('<')
        && let Some(close) = body.find(['<', '>', '\n']).filter(|&i| i > 0 && body[i..].starts_with(">)"))
    {
        return Some((from + close + 3, &body[..close], true));
    }
    let mut index = from;
    loop {
        index += line[index..].find(['(', ')', '\n'])?;
        match line.as_bytes()[index] {
            b')' => return Some((index + 1, &line[from..index], false)),
            b'(' => {
                let body = &line[index + 1..];
                index += body.find(['(', ')', '\n']).filter(|&i| body.as_bytes()[i] == b')')? + 2;
            }
            _ => return None,
        }
    }
}

/// `WORD` at `at`: an optional `(`, then non-delimiters and paren groups such as `(1)`, then an optional `)`;
/// the word leaves out the outer parens.
fn word_at(line: &str, at: usize) -> Option<(usize, &str)> {
    let body = |start: usize| -> Option<usize> {
        let mut index = start;
        while let Some(c) = line[index..].chars().next() {
            if !delimiter(c) {
                index += c.len_utf8();
            } else if c == '(' {
                let group = &line[index + 1..];
                match group.find(delimiter) {
                    Some(close) if group.as_bytes()[close] == b')' => index += close + 2,
                    _ => break,
                }
            } else {
                break;
            }
        }
        (index > start).then_some(index)
    };
    let (start, end) = match (line.as_bytes()[at] == b'(').then(|| body(at + 1)).flatten() {
        Some(end) => (at + 1, end),
        None => (at, body(at)?),
    };
    let next = end + usize::from(line.as_bytes().get(end) == Some(&b')'));
    Some((next, &line[start..end]))
}

/// The paths a line's link targets, words and spans may be. A span with spaces may hold several, as in `ffmpeg -i
/// in.mov out.mp4`, so its words count too, and only as words: nothing in a span is decoded or read as a link.
/// Lend UTF-8 slices directly to the path filter instead of collecting every word and span on a matching line.
fn visit_mentions(line: &str, mut visit: impl FnMut(&str)) {
    let mut at = 0;
    while at < line.len() {
        let Some((end, mention)) = mention_at(line, at) else {
            at += line[at..].chars().next().unwrap().len_utf8();
            continue;
        };
        at = end;
        match mention {
            Err(target) => {
                // A link target is one URL: a title may follow it, and a path in it may be %-escaped.
                let target = target.trim_matches(js_space);
                if !has_file_scheme(target) && target.contains('%') {
                    visit(percent_decode(target).as_deref().unwrap_or(target));
                } else {
                    visit(target);
                }
            }
            Ok(span) => {
                let span = span.trim_matches(js_space);
                if !span.chars().any(js_space) {
                    visit(word(span));
                    continue;
                }
                visit(span);
                let mut index = 0;
                while index < span.len() {
                    match word_at(span, index) {
                        Some((end, part)) => {
                            visit(word(part));
                            index = end;
                        }
                        None => index += span[index..].chars().next().unwrap().len_utf8(),
                    }
                }
            }
        }
    }
}

/// A target's title: `path "title"` at its end.
fn strip_title(target: &str) -> &str {
    let Some(rest) = target.strip_suffix('"') else { return target };
    let Some(open) = rest.rfind('"') else { return target };
    let before = &rest[..open];
    match before.chars().last() {
        Some(c) if js_space(c) && !rest[open + 1..].contains('\n') => &before[..before.len() - c.len_utf8()],
        _ => target,
    }
}

/// `word`: a word ends before a sentence's punctuation, may be wrapped in `*` emphasis, and names the value of a
/// `key=value` flag such as `--output=out.mp4`. A lone `*` stays, so a glob is still one.
fn word(text: &str) -> &str {
    const PUNCTUATION: &[char] = &['.', ',', ';', ':', '!', '?', '。', '、', '，', '．', '；', '：', '！', '？', '…'];
    let bare = text.trim_end_matches(PUNCTUATION);
    let bare = bare.trim_end_matches('*');
    let stars = bare.len() - bare.trim_start_matches('*').len();
    let bare = match bare[stars..].chars().next() {
        Some(next) if stars > 0 && !matches!(next, '*' | '/' | '.' | '\\') => &bare[stars..],
        _ => bare,
    };
    let key = bare.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').count();
    if key > 0 && bare[key..].starts_with('=') { &bare[key + 1..] } else { bare }
}

/// `mentionPath`: the server path a mention names, if any.
fn mention_path<'a>(mention: &'a str, flavor: Flavor, home: Option<&str>) -> Option<Cow<'a, str>> {
    // A glob, or a URL's query, names no one file.
    if mention.contains(['*', '?']) {
        return None;
    }
    let file = if has_file_scheme(mention) { Cow::Owned(file_url_path(mention)?) } else { Cow::Borrowed(mention) };
    let bytes = file.as_bytes();
    // A UNC path or a protocol-relative URL names another host, which a check would contact.
    if file.is_empty() || (bytes.len() >= 2 && matches!(bytes[0], b'\\' | b'/') && matches!(bytes[1], b'\\' | b'/')) {
        return None;
    }
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') {
        return (flavor == Flavor::Windows).then_some(file);
    }
    // Other schemes, such as http:, data:, and media:, name no server file.
    let scheme = bytes.iter().position(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-')));
    if bytes[0].is_ascii_alphabetic() && scheme.is_some_and(|end| end > 0 && bytes[end] == b':') {
        return None;
    }
    if bytes.len() >= 2 && bytes[0] == b'~' && matches!(bytes[1], b'\\' | b'/') {
        return home.map(|home| Cow::Owned(flavor.join(&[home, &file[2..]])));
    }
    Some(file)
}

/// `fileURLPath`: a local `file:` URL's path, without a fragment or another host.
fn file_url_path(mention: &str) -> Option<String> {
    let url = opencode_api::js::parse_url(mention).ok()?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "file" || url.fragment().is_some_and(|fragment| !fragment.is_empty()) || !host.is_empty() {
        return None;
    }
    let path = percent_decode(url.path())?;
    let bytes = path.as_bytes();
    let drive =
        bytes.len() >= 4 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' && bytes[3] == b'/';
    Some(if drive { path[1..].to_owned() } else { path })
}

/// `lazy:<session>:<sha256>`: an inline file of an unloaded message, kept by the hash of its bytes rather than the
/// bytes. The message is the first part of the item's id.
pub fn lazy_uri(session: &str, bytes: &[u8]) -> String {
    format!("lazy:{session}:{}", opencode_util::hash::sha256_hex(bytes))
}

/// The session and hash of a [`lazy_uri`].
pub fn lazy(uri: &str) -> Option<(&str, &str)> {
    uri.strip_prefix("lazy:")?.rsplit_once(':')
}

// The memo below is thread-local and clears as a unit. A gallery which
// reused its previous projection must observe every clear, including one
// caused by a different tile or the selection itself.
thread_local!(static KEY_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });

pub(super) fn key_epoch() -> Option<u64> {
    let epoch = KEY_EPOCH.get();
    (epoch != u64::MAX).then_some(epoch)
}

/// The hash of an inline file's bytes, which a data URI, a [`lazy_uri`] and a media ref of the same bytes share. A
/// data URI hashes once: its hash is kept by its item and the end of its bytes, which a draft's next file changes.
pub fn content_key(item: &MediaItem) -> Option<std::sync::Arc<str>> {
    type Keys = std::collections::HashMap<(String, usize, String), std::sync::Arc<str>>;
    thread_local!(static KEYS: std::cell::RefCell<Keys> = std::cell::RefCell::default());
    if let Some(hash) = media_hash(&item.uri).or_else(|| lazy(&item.uri).map(|(_, hash)| hash)) {
        return Some(format!("sha256:{hash}").into());
    }
    if !item.uri.starts_with("data:") {
        return None;
    }
    let tail = item.uri.get(item.uri.len().saturating_sub(64)..).unwrap_or_default();
    let memo = (item.id.clone(), item.uri.len(), tail.to_owned());
    if let Some(key) = KEYS.with_borrow(|keys| keys.get(&memo).cloned()) {
        return Some(key);
    }
    let key: std::sync::Arc<str> = format!("sha256:{}", data_uri_sha256(&item.uri)?).into();
    KEYS.with_borrow_mut(|keys| {
        if keys.len() >= 1024 {
            keys.clear();
            KEY_EPOCH.set(KEY_EPOCH.get().saturating_add(1));
        }
        keys.insert(memo, key.clone());
    });
    Some(key)
}

// A multiple of four base64 bytes, and 48 KiB of decoded scratch.
const HASH_CHUNK: usize = 64 * 1024;

/// Hash the bytes denoted by data_uri, without owning large decoded data
/// just for its digest. Ordinary small payloads keep the fast one-shot path.
fn data_uri_sha256(uri: &str) -> Option<String> {
    use base64::Engine;
    use opencode_util::hash::sha256_hex;

    if uri.len() <= 1024 * 1024 {
        return Some(sha256_hex(&opencode_ui::prompt_input::attach::data_uri(uri)?));
    }
    let (payload, encoded) = opencode_ui::prompt_input::attach::data_uri_payload(uri)?;
    if !encoded {
        return Some(sha256_hex(payload.as_bytes()));
    }
    if payload.len() <= 1024 * 1024 {
        return Some(sha256_hex(&base64::engine::general_purpose::STANDARD.decode(payload).ok()?));
    }
    hash_base64(payload.as_bytes())
}

#[inline(never)]
fn hash_base64(payload: &[u8]) -> Option<String> {
    use base64::Engine;
    use opencode_util::hash::Sha256;

    // Reject an invalid final chunk (including padding/trailing bits) before
    // hashing the prefix. The same scratch is reused in the ordered pass.
    if payload.len() % 4 != 0 {
        return None;
    }
    let final_start = (payload.len().checked_sub(1)? / HASH_CHUNK) * HASH_CHUNK;
    let mut decoded = [0; HASH_CHUNK / 4 * 3];
    base64::engine::general_purpose::STANDARD
        .decode_slice(&payload[final_start..], &mut decoded)
        .ok()?;
    let mut hash = Sha256::default();
    let mut chunks = payload.chunks(HASH_CHUNK).peekable();
    while let Some(chunk) = chunks.next() {
        let count = base64::engine::general_purpose::STANDARD.decode_slice(chunk, &mut decoded).ok()?;
        // Padding is legal only in the final chunk of the entire payload.
        if chunks.peek().is_some() && count != decoded.len() {
            return None;
        }
        hash.update(&decoded[..count]);
    }
    Some(hash.finish())
}

/// The blob hash of a `media:<hash>` ref.
pub fn media_hash(uri: &str) -> Option<&str> {
    let hash = uri.strip_prefix("media:")?;
    (hash.len() == 64 && hash.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))).then_some(hash)
}

/// `locationPath`: the `/`-separated path of a server file inside `directory`. On a POSIX server, a backslash is part
/// of a name.
pub fn location_path(file: &str, directory: &str) -> Option<String> {
    let flavor = Flavor::of(directory);
    // A path of the other flavor, such as a drive path on a POSIX server, is not inside the directory.
    if !flavor.is_absolute(file) {
        return None;
    }
    let relative = flavor.relative(directory, file);
    if relative.is_empty()
        || relative == ".."
        || relative.starts_with(&format!("..{}", flavor.sep()))
        || flavor.is_absolute(&relative)
    {
        return None;
    }
    Some(relative.replace(flavor.sep(), "/"))
}

/// `fileURL`: the `file://` URL of a POSIX or Windows server path. On a POSIX server, a backslash is part of a name.
pub fn file_url(file: &str) -> String {
    let windows = Flavor::of(file) == Flavor::Windows;
    let path = file.replace('%', "%25");
    let path = if windows { path.replace('\\', "/") } else { path.replace('\\', "%5C") };
    let path = if path.starts_with('/') { path } else { format!("/{path}") };
    let mut url = opencode_api::js::parse_url("file:///").expect("a file URL");
    url.set_path(&path);
    url.into()
}

/// `viewerMedia`: each file once, at its first appearance, and where `item`'s file sits, or the last item without one.
pub fn viewer_media(items: &[MediaItem], item: Option<&MediaItem>) -> (Vec<MediaItem>, usize) {
    if items.is_empty() {
        return (Vec::new(), 0);
    }
    let mut sources = IndexSet::new();
    let mut selected = Vec::with_capacity(items.len());
    selected.extend(items.iter().filter(|entry| sources.insert(media_source(entry))).cloned());
    selected.shrink_to_fit();
    (selected, selected_index(&sources, item).unwrap_or(0))
}

/// Only the caller knows if a missing item means "wait for a page", "show the
/// last file" or "keep the current viewer". Compute its position while deduplicating.
pub(super) fn selection(items: Vec<MediaItem>, item: Option<&MediaItem>) -> (Vec<MediaItem>, Option<usize>) {
    let (items, index, _) = select_items::<false>(items, item);
    (items, index)
}

/// Whether the same projection could run again without mutating or seeing
/// different memo entries. Any failed data-URI lookup or clear disqualifies
/// it: another source may later insert the same approximate key.
pub(super) fn selection_certified(
    items: Vec<MediaItem>,
    item: Option<&MediaItem>,
    memo: u64,
) -> (Vec<MediaItem>, Option<usize>, bool) {
    let (items, index, stable) = select_items::<true>(items, item);
    (items, index, stable && key_epoch() == Some(memo))
}

fn select_items<const CERTIFY: bool>(
    mut items: Vec<MediaItem>,
    item: Option<&MediaItem>,
) -> (Vec<MediaItem>, Option<usize>, bool) {
    if items.is_empty() {
        return (items, None, true);
    }
    let mut sources = indexmap::IndexSet::new();
    let mut stable = true;
    let mut source = |entry: &MediaItem| {
        let key = media_source(entry);
        // For a data URI, only the unchanged URI fallback reuses this Arc.
        // File-path precedence and successful memo/hash lookups return a
        // distinct key. A fallback may become a memo hit later.
        if CERTIFY && Arc::ptr_eq(&key, &entry.uri) && entry.uri.starts_with("data:") {
            stable = false;
        }
        key
    };
    items.retain(|entry| sources.insert(source(entry)));
    let index = match item {
        Some(item) => sources.get_index_of(&source(item)),
        None => sources.len().checked_sub(1),
    };
    // The viewer can outlive a page with many references to just one file.
    items.shrink_to_fit();
    (items, index, stable)
}

fn selected_index(sources: &IndexSet<std::sync::Arc<str>>, item: Option<&MediaItem>) -> Option<usize> {
    match item {
        Some(item) => sources.get_index_of(&media_source(item)),
        None => sources.len().checked_sub(1),
    }
}

/// `mediaName`: the file name without the path a pasted file carries as its name, or the kind. A backslash
/// separates names only in a Windows path.
pub fn media_name(item: &MediaItem) -> String {
    item.name
        .as_deref()
        .map(|name| Flavor::of(name).basename(name))
        .filter(|name| !name.is_empty())
        .map_or_else(|| item.kind.name().to_owned(), str::to_owned)
}

/// `mediaPath`: the item's path on this machine, or a `file:` URL's path on the session's server in that server's
/// flavor: a Windows server's drive or UNC path keeps its backslashes and host.
pub fn media_path(item: &MediaItem) -> Option<String> {
    item.path.clone().or_else(|| media_uri_path(item))
}

fn media_uri_path(item: &MediaItem) -> Option<String> {
    let uri = if has_file_scheme(&item.uri) { Some(&*item.uri) } else { item.source.as_deref() };
    let url = opencode_api::js::parse_url(uri?).ok().filter(|url| url.scheme() == "file")?;
    let raw = url.path();
    let pathname = percent_decode(raw).unwrap_or_else(|| raw.to_owned());
    if let Some(host) = url.host_str().filter(|host| !host.is_empty()) {
        return Some(format!("\\\\{host}{}", pathname.replace('/', "\\")));
    }
    let bytes = pathname.as_bytes();
    if bytes.len() >= 4 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' && bytes[3] == b'/' {
        return Some(pathname[1..].replace('/', "\\"));
    }
    Some(pathname)
}

fn has_file_scheme(uri: &str) -> bool {
    uri.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
}

/// `decodeURIComponent`, or `None` for a malformed escape.
pub fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `mediaFileKey`: [`media_path`] spelled one way for every spelling of the file: a Windows drive whatever its
/// letter's case.
pub fn media_file_key(item: &MediaItem) -> Option<String> {
    media_path(item).map(file_key)
}

fn file_key(file: String) -> String {
    let bytes = file.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_lowercase() && bytes[1] == b':' {
        format!("{}{}", file[..1].to_uppercase(), &file[1..])
    } else {
        file
    }
}

/// `mediaSource`: a file however its URL is encoded, the [`content_key`] of an inline file, or the URI itself, shared.
pub fn media_source(item: &MediaItem) -> std::sync::Arc<str> {
    let file = media_uri_path(item).map(file_key).map(Into::into);
    file.or_else(|| content_key(item)).unwrap_or_else(|| item.uri.clone())
}

#[cfg(test)]
mod pending_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selection_certificate_observes_memo_evictions_and_unresolved_data() {
        let data = |id: &str, first: &str| MediaItem {
            id: id.into(),
            kind: MediaKind::Image,
            mime: "image/png".into(),
            uri: format!("data:image/png;base64,{first}{}", "AAAA".repeat(20)).into(),
            name: None,
            path: None,
            source: None,
            location: None,
        };
        let evict = |prefix: &str| {
            let before = key_epoch();
            for index in 0..=1024 {
                content_key(&data(&format!("{prefix}-{index}"), "AAAA")).unwrap();
                if key_epoch() != before {
                    return;
                }
            }
            panic!("expected memo eviction");
        };
        evict("initial");
        let a = data("collision", "QUJD");
        let b = data("collision", "REVG");
        assert_eq!(a.uri.len(), b.uri.len());
        assert_eq!(&a.uri[a.uri.len() - 64..], &b.uri[b.uri.len() - 64..]);
        let hash = content_key(&a).unwrap();
        let reference = MediaItem { uri: hash.replacen("sha256:", "media:", 1).into(), id: "ref".into(), ..a.clone() };
        let before = key_epoch();
        let (items, index, stable) = selection_certified(vec![b.clone(), reference.clone()], Some(&b), key_epoch().unwrap());
        assert!(stable);
        assert_eq!(items.len(), 1);
        assert_eq!(index, Some(0));
        assert_eq!(before, key_epoch());
        evict("external");
        let (items, index, stable) = selection_certified(vec![b.clone(), reference.clone()], Some(&b), key_epoch().unwrap());
        assert!(stable);
        assert_eq!(items.len(), 2);
        assert_eq!(index, Some(0));
        assert_ne!(before, key_epoch());
        let invalid = data("malformed", "!AAA");
        let valid = data("malformed", "AAAA");
        let before = key_epoch();
        let (_, _, stable) = selection_certified(vec![invalid.clone()], Some(&invalid), key_epoch().unwrap());
        assert!(!stable);
        let valid_hash = content_key(&valid).unwrap();
        assert_eq!(before, key_epoch(), "an insert, not a clear");
        assert_eq!(content_key(&invalid).unwrap(), valid_hash, "the existing approximate key can now hit");
        let selected_only = data("unresolved-selected", "!AAA");
        let (_, index, stable) = selection_certified(vec![valid.clone()], Some(&selected_only), key_epoch().unwrap());
        assert_eq!(index, None);
        assert!(!stable);
        let before = key_epoch();
        let many = (0..=1024).map(|index| data(&format!("self-{index}"), "AAAA")).collect();
        let (_, _, stable) = selection_certified(many, None, key_epoch().unwrap());
        assert!(!stable, "selection cleared its own memo");
        assert_ne!(before, key_epoch());
    }

    #[test]
    fn streaming_data_uri_digest_matches_the_existing_decoder() {
        use base64::Engine;
        use opencode_ui::prompt_input::attach::data_uri;
        let check = |uri: &str| {
            assert_eq!(
                data_uri_sha256(uri),
                data_uri(uri).map(|bytes| opencode_util::hash::sha256_hex(&bytes))
            );
        };
        for uri in [
            "data:,a%20😀", "data:;base64,", "data:;base64, Qg==\u{2003}", "data:;base64,QR==",
            "data:;base64,QQ=", "data:;base64,Q Q==", "data:no-comma", "invalid"
        ] {
            check(uri);
        }
        for size in [49151, 49152, 49153, 49154, 147457, 786432, 786433, 1048577] {
            let bytes: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
            let payload = base64::engine::general_purpose::STANDARD.encode(bytes);
            check(&format!("data:;base64,\u{2003}{payload}\n"));
            for pos in [0, HASH_CHUNK - 2, HASH_CHUNK - 1, HASH_CHUNK, payload.len() - 1] {
                if pos >= payload.len() {
                    continue;
                }
                for bad in ['!', ' ', '='] {
                    let mut altered = payload.clone();
                    altered.replace_range(pos..pos + 1, &bad.to_string());
                    check(&format!("data:;base64,{altered}"));
                }
            }
        }
        // A complete block of valid padded base64 is not valid in the
        // middle of a larger base64 payload.
        let padded = base64::engine::general_purpose::STANDARD.encode(vec![1; 49151]);
        assert_eq!(padded.len(), HASH_CHUNK);
        let uri = format!("data:;base64,{padded}{}AAAA", "AAAA".repeat(262144));
        assert!(data_uri_sha256(&uri).is_none());
        check(&uri);
    }

    #[test]
    fn a_tool_strip_shares_only_matching_uri_bytes_and_refreshes_its_metadata() {
        use std::sync::Arc;

        let make = |uri: &str, name: &str, status: &str| -> SessionMessageAssistantTool {
            serde_json::from_value(json!({
                "type": "tool", "id": "call", "name": "demo", "time": {"created": 1},
                "state": {"status":status, "input":{}, "error":{"type":"tool","message":"failed after output"}, "content":[
                    {"type":"text", "text":"before"},
                    {"type":"file", "mime":"image/png", "uri":"data:image/png;base64,"},
                    {"type":"file", "mime":"image/png", "name":name, "uri":uri}
                ]}
            }))
            .unwrap()
        };
        let a = "data:image/png;base64,QUJD";
        let b = "data:image/png;base64,QXJD";
        let old = tool_media("msg", &make(a, "first.png", "completed"));
        assert_eq!(old[0].id, "msg:tool:call:2");
        let renamed = make(a, "renamed.png", "error");
        let same = tool_media_reusing("msg", &renamed, &old);
        assert_eq!(same, tool_media("msg", &renamed));
        assert!(Arc::ptr_eq(&old[0].uri, &same[0].uri));
        assert_eq!(same[0].name.as_deref(), Some("renamed.png"));
        let changed = make(b, "renamed.png", "error");
        let current = tool_media_reusing("msg", &changed, &same);
        assert_eq!(current, tool_media("msg", &changed));
        assert!(!Arc::ptr_eq(&same[0].uri, &current[0].uri));
        assert_eq!(old[0].uri.as_ref(), a);
        assert_eq!(current[0].uri.as_ref(), b);

        let archived = project_tool_media("msg", &renamed, &[], Some("ses:a"));
        let expected = MediaItem { uri: lazy_uri("ses:a", b"ABC").into(), ..same[0].clone() };
        assert_eq!(archived, [expected]);

        let invalid = make("data:image/png;base64,##", "bad.png", "completed");
        assert_eq!(project_tool_media("msg", &invalid, &[], Some("ses:a")), tool_media("msg", &invalid));
    }

    #[test]
    fn gallery_existence_matches_full_file_projection() {
        use opencode_api::generated::{SessionMessageAssistant, SessionMessageAssistantContentItem, SessionMessageSystem, SessionMessageUser};
        let system = SessionMessageInfo::System(SessionMessageSystem { text: "image.png".into(), ..Default::default() });
        assert!(!message_has_media(&system, None, false));
        assert!(message_media(&system, None, false).is_empty());
        let attachments = [
            json!({ "data":"QUJD", "mime":"application/pdf", "name":"report.pdf", "source":{"type":"inline"} }),
            json!({ "data":"QUJD", "mime":"application/octet-stream", "name":"clip.MP4", "source":{"type":"inline"} }),
            json!({ "data":"QUJD", "mime":"image/png", "name":"image.png", "source":{"type":"inline"},
                "mention":{"text":"@image", "start":0, "end":6} }),
            json!({ "data":"QUJD", "mime":"IMAGE/PNG", "source":{"type":"inline"} }),
            json!({ "data":"bad payload", "mime":"text/plain", "name":"name.png", "source":{"type":"inline"} }),
        ];
        for first in 0..attachments.len() {
            for last in 0..attachments.len() {
                for duplicate in [false, true] {
                    let mut files = vec![attachments[first].clone(), attachments[last].clone()];
                    if duplicate { files.push(attachments[last].clone()); }
                    let message = SessionMessageInfo::User(SessionMessageUser {
                        id: "user".into(),
                        files: Some(serde_json::from_value(json!(files)).unwrap()),
                        ..Default::default()
                    });
                    assert_eq!(message_has_media(&message, None, false), !message_media(&message, None, false).is_empty());
                }
            }
        }
        for state in ["completed", "error", "future-state"] {
            for (mime, name, uri) in [
                ("image/png", "a.png", "data:image/png;base64,"),
                ("image/png", "a.png", "data:image/png;base64,QUJD"),
                ("image/png", "a.png", "file:///work/a.png"),
                ("application/octet-stream", "clip.MP4", "data:application/octet-stream;base64,QUJD"),
                ("text/plain", "a.png", "data:text/plain;base64,QUJD"),
            ] {
                let tool: SessionMessageAssistantTool = serde_json::from_value(json!({
                    "type":"tool", "id":"call", "name":"demo", "time":{"created":1},
                    "state":{"status":state, "input":{}, "error":{"type":"tool","message":"error"}, "content":[
                        {"type":"text","text":"before"}, {"type":"file","mime":mime,"name":name,"uri":uri}
                    ]}
                })).unwrap();
                let message = SessionMessageInfo::Assistant(SessionMessageAssistant {
                    id: "assistant".into(),
                    content: vec![SessionMessageAssistantContentItem::Tool(tool)],
                    ..Default::default()
                });
                assert_eq!(message_has_media(&message, None, false), !message_media(&message, None, false).is_empty());
            }
        }
    }

    #[test]
    fn non_media_files_are_skipped_without_changing_visible_attachment_indices() {
        let files: Vec<PromptFileAttachment> = serde_json::from_value(json!([
            { "data": "QUJD", "mime": "application/pdf", "name": "report.pdf", "source": { "type": "inline" } },
            {
                "data": "QUJD", "mime": "application/octet-stream", "name": "clip.MP4",
                "source": { "type": "uri", "uri": "file:///work/clip.MP4" }
            }
        ]))
        .unwrap();
        let items = user_files::<false>("msg", Some(&files), None, &[]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "msg:file:1");
        assert_eq!(items[0].kind, MediaKind::Video);
        assert_eq!(&*items[0].uri, "data:application/octet-stream;base64,QUJD");
        assert_eq!(items[0].source.as_deref(), Some("file:///work/clip.MP4"));
    }

    #[test]
    fn the_inbox_and_transcript_share_one_media_projection() {
        let mut name = 0;
        let mut pending = |kind: &str, payload: serde_json::Value| {
            name += 1;
            serde_json::from_value::<SessionInboxInfo>(json!({
                "id": format!("msg_{name}"),
                "sessionID": "session",
                "time": { "created": 1 },
                "delivery": "steer",
                "type": kind,
                "payload": payload
            }))
            .unwrap()
        };
        let location = LocationRef { directory: "/work".into(), workspace_id: None };
        let attached = json!({
            "data": "QUJD", "mime": "image/png", "name": "image.png", "source": { "type": "inline" },
            "mention": { "text": "@image", "start": 0, "end": 6 }
        });
        let user = pending(
            "user",
            json!({
                "text": "ignored body",
                "files": [attached, attached, {
                    "data": format!("media:{}", "a4".repeat(32)), "mime": "video/mp4", "name": "clip.mp4",
                    "source": { "type": "uri", "uri": "file:///work/clip.mp4" }
                }],
                "metadata": { "largeIgnoredValue": "ignored metadata" }
            }),
        );
        let media = pending_media(&user, Some(&location), false).unwrap();
        assert_eq!(media.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(), ["msg_1:file:0", "msg_1:file:2"]);
        assert_eq!(&*media[0].uri, "data:image/png;base64,QUJD");
        assert_eq!(media[1].source.as_deref(), Some("file:///work/clip.mp4"));
        let mut items = vec![user, pending("user", json!({ "text": "", "files": [] }))];
        for (text, state) in [
            ("Saved image: /work/a.png (1 KiB).", "completed"),
            ("Saved image: /outside/a.png (1 KiB).", "completed"),
            ("Saved image: C:\\work\\a.png (1 KiB).", "completed"),
            ("Saved image: /work/a.png (1 KiB).", "failed"),
            ("Saved image: a.png (1 KiB).", "completed"),
        ] {
            items.push(pending(
                "synthetic",
                json!({
                    "text": text,
                    "metadata": { "source": "generate_image", "state": state }
                }),
            ));
        }
        items.push(pending("unknown-future-item", json!({})));
        for item in &items {
            for location in [None, Some(&location)] {
                for local in [false, true] {
                    let prior = opencode_store::inbox::row(item).map(|row| message_media(&row, location, local));
                    assert_eq!(pending_media(item, location, local), prior, "{item:?}");
                    if let Some(message) = opencode_store::inbox::row(item) {
                        assert_eq!(
                            message_has_media(&message, location, local),
                            !message_media(&message, location, local).is_empty(),
                            "{item:?}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod user_media_reuse_tests {
    use super::*;
    use opencode_api::generated::{PromptBase64, PromptFileSource, PromptMention};

    fn image(data: String, name: &str) -> PromptFileAttachment {
        PromptFileAttachment {
            data: PromptBase64(data),
            mime: "image/png".to_owned(),
            source: PromptFileSource::Inline(Default::default()),
            name: Some(name.to_owned()),
            description: None,
            mention: Some(PromptMention { text: "@image".to_owned(), ..Default::default() }),
        }
    }

    #[test]
    fn user_media_reuses_only_exact_uri_bytes_and_refreshes_metadata() {
        let mut a = image("QQ==".repeat(256 * 1024), "old");
        let mut b = image(format!("media:{}", "a".repeat(64)), "reference");
        let mut other = image("bad payload".to_owned(), "file.txt");
        other.mime = "text/plain".to_owned();
        let first = user_files::<false>("old", Some(&[other.clone(), a.clone(), b.clone(), b.clone()]), None, &[]);
        assert_eq!(first.len(), 2);
        a.name = Some("new".to_owned());
        let next_files = [other, a.clone(), b.clone(), b.clone()];
        let next = user_files::<true>("new", Some(&next_files), None, &first);
        assert_eq!(next, user_files::<false>("new", Some(&next_files), None, &[]));
        assert!(Arc::ptr_eq(&next[0].uri, &first[0].uri));
        assert!(Arc::ptr_eq(&next[1].uri, &first[1].uri));
        assert_eq!(next[0].name.as_deref(), Some("new"));
        assert_eq!(next[0].id, "new:file:1");

        a.data.0.push('x');
        b.mime = "video/mp4".to_owned();
        let changed = [a, b];
        let fresh = user_files::<true>("new", Some(&changed), None, &next);
        assert_eq!(fresh, user_files::<false>("new", Some(&changed), None, &[]));
        assert!(!Arc::ptr_eq(&fresh[0].uri, &next[0].uri));
        assert!(Arc::ptr_eq(&fresh[1].uri, &next[1].uri));
        assert_eq!(fresh[1].kind, MediaKind::Video);
        let reversed = [changed[1].clone(), changed[0].clone()];
        let reordered = user_files::<true>("new", Some(&reversed), None, &fresh);
        assert_eq!(reordered, user_files::<false>("new", Some(&reversed), None, &[]));
        assert!(user_files::<true>("new", None, None, &fresh).is_empty());
    }
}
