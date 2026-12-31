//! Rich media over generated inputs, including gallery identity, the strip's fit, the seek bar's columns,
//! the seek throttle, the poster cap under random scrolling, and the wiring from a tile to the viewer.

use crate::support::model::{self, Failure, Model, Rng};
use crate::support::{self, Fake, Harness, user};

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use opencode_api::generated::{LocationRef, SessionMessageInfo};
use opencode_local::cli_config::Info;
use opencode_tui::media::model::{self as media, MediaItem, MediaKind};
use opencode_tui::media::seek::{Throttle, head, time_at};
use opencode_tui::media::tile::strip_tiles;
use opencode_tui::{Deps, Route};
use opencode_util::temp::TempDir;
use opentui::prelude::*;
use opentui::testing::TestApp;
use serde_json::{Value, json};

const ID: &str = "ses_media";

fn fixture(name: &str) -> String {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/all/fixtures/media").join(name);
    base64::engine::general_purpose::STANDARD.encode(std::fs::read(file).unwrap())
}

#[tokio::test]
async fn picture_decodes_the_same_image_from_remote_and_local_sources() {
    use opencode_api::client::Client;
    use opencode_api::generated::AbsolutePath;
    use opencode_api::memory::{Memory, Route as MemoryRoute};
    use opencode_tui::media::files::{LIMITS, MediaFiles, Sources, image_bytes, picture};

    let png = include_bytes!("fixtures/media/image.png");
    let hash = "0".repeat(64);
    let blob = format!("/api/experimental/media/{hash}");
    let file = "/api/fs/read/photo.png";
    let memory = Memory::new(vec![
        MemoryRoute::body("GET", &blob, 200, Some("image/png"), &png[..]),
        MemoryRoute::body("GET", file, 200, Some("image/png"), &png[..]),
    ]);
    let temp = opencode_util::temp::tempdir().unwrap();
    let local = temp.path().join("photo.png");
    std::fs::write(&local, png).unwrap();
    let sources = Sources {
        files: MediaFiles::new(temp.path().join("cache"), LIMITS),
        local_server: false,
        client: Client::with_transport("http://memory.invalid", Arc::new(memory.clone())).unwrap(),
    };
    let item = |uri: String| MediaItem {
        id: "photo".into(),
        kind: MediaKind::Image,
        mime: "image/png".into(),
        uri: uri.into(),
        name: Some("photo.png".into()),
        path: None,
        source: None,
        location: Some(LocationRef { directory: AbsolutePath("/project".into()), workspace_id: None }),
    };
    let media = item(format!("media:{hash}"));
    let remote = item("file:///project/photo.png".into());
    let data = item(format!("data:image/png;base64,{}", fixture("image.png")));
    // A usable local path takes precedence over the remote URI.
    let local = MediaItem { path: Some(local.to_string_lossy().into_owned()), ..remote.clone() };

    for item in [media, remote, data, local] {
        let raw: Vec<u8> = image_bytes(item.clone(), sources.clone()).await.unwrap();
        assert_eq!(&raw[..], &png[..]);
        for target in [None, Some((4, 4))] {
            let pixels = picture(item.clone(), sources.clone(), target).await.unwrap();
            let expected = match target {
                None => opencode_plugin::image::decode(png),
                Some(size) => opencode_plugin::image::thumbnail(png, size),
            }
            .unwrap();
            assert_eq!((pixels.width, pixels.height, pixels.rgba), (expected.width, expected.height, expected.rgba));
        }
    }
    let paths: Vec<_> = memory.requests().into_iter().map(|request| request.path).collect();
    assert_eq!(paths, [blob.as_str(), blob.as_str(), blob.as_str(), file, file, file]);
    let invalid = item("data:image/png;base64,AA==".into());
    assert!(matches!(picture(invalid, sources, None).await, Err(error) if error == "The picture does not decode"));
}

const MIMES: &[&str] = &[
    "image/png",
    "IMAGE/JPEG",
    "video/mp4",
    "Video/QuickTime",
    "video/x-m4v",
    "video/webm",
    "application/octet-stream",
    "",
    "text/plain",
    "application/pdf",
];
const NAMES: &[&str] = &[
    "a.png",
    "clip.MOV",
    "dir/b.m4v",
    "C:\\clips\\c.mp4",
    "dir\\d.mp4",
    ".mp4",
    "x.tar.gz",
    "photo.JPEG",
    "movie.webm",
    "notes",
    "",
];
const URIS: &[&str] = &[
    "file:///tmp/a%20b.mp4",
    "file:///tmp/a b.mp4",
    "file:///c:/clips/x.png",
    "file:///C:/clips/x.png",
    "file://server/share/y.mov",
    "file://localhost/tmp/z.mp4",
    "file:///tmp/bad%ZZ.mp4",
    "file:///tmp/%E2%9C%93.png",
    "data:video/mp4;base64,AAAA",
    "data:image/png;base64,iVBO",
    "media:0000000000000000000000000000000000000000000000000000000000000000",
    "https://example.com/a.mp4",
];

fn kind(rng: &mut Rng) -> MediaKind {
    *rng.pick(&[MediaKind::Image, MediaKind::Video, MediaKind::Other])
}

// The table covers the finite MIME and filename vocabularies above. A known
// type takes precedence over even a conflicting extension.
fn expected_kind(mime: &str, name: Option<&str>) -> MediaKind {
    match mime {
        "image/png" | "IMAGE/JPEG" => MediaKind::Image,
        "video/mp4" | "Video/QuickTime" | "video/x-m4v" | "video/webm" => MediaKind::Video,
        "application/octet-stream" | "" => match name {
            Some("a.png" | "photo.JPEG") => MediaKind::Image,
            Some("clip.MOV" | "dir/b.m4v" | "C:\\clips\\c.mp4" | "dir\\d.mp4") => MediaKind::Video,
            _ => MediaKind::Other,
        },
        "text/plain" | "application/pdf" => MediaKind::Other,
        _ => panic!("unexpected test MIME {mime}"),
    }
}

fn expected_path(uri: &str) -> Option<&'static str> {
    Some(match uri {
        "file:///tmp/a%20b.mp4" | "file:///tmp/a b.mp4" => "/tmp/a b.mp4",
        "file:///c:/clips/x.png" => "c:\\clips\\x.png",
        "file:///C:/clips/x.png" => "C:\\clips\\x.png",
        "file://server/share/y.mov" => "\\\\server\\share\\y.mov",
        "file://localhost/tmp/z.mp4" => "/tmp/z.mp4",
        "file:///tmp/bad%ZZ.mp4" => "/tmp/bad%ZZ.mp4",
        "file:///tmp/%E2%9C%93.png" => "/tmp/✓.png",
        other => {
            assert!(!other.starts_with("file:"), "missing expected path for {other}");
            return None;
        }
    })
}

fn key(path: &str) -> &str {
    if path == "c:\\clips\\x.png" { "C:\\clips\\x.png" } else { path }
}

fn item(rng: &mut Rng, id: usize) -> MediaItem {
    let pick = |rng: &mut Rng, pool: &[&str]| (rng.below(4) > 0).then(|| (*rng.pick(pool)).to_owned());
    MediaItem {
        id: format!("i{id}"),
        kind: kind(rng),
        mime: (*rng.pick(MIMES)).to_owned(),
        uri: (*rng.pick(URIS)).into(),
        name: pick(rng, NAMES),
        path: (rng.below(4) == 0).then(|| (*rng.pick(&["/home/me/v.mp4", "C:\\v\\w.MOV", "/tmp/x.png"])).to_owned()),
        source: (rng.below(3) == 0).then(|| (*rng.pick(URIS)).to_owned()),
        location: None,
    }
}

#[test]
fn media_kind_paths_and_unique_gallery_selection() {
    for mime in MIMES {
        for name in NAMES {
            let name = (!name.is_empty()).then_some(*name);
            assert_eq!(media::media_kind(mime, name), expected_kind(mime, name), "{mime} {name:?}");
        }
    }
    let mut rng = Rng::new(7);
    let items: Vec<_> = (0..400).map(|id| item(&mut rng, id)).collect();
    let mut sources = Vec::new();
    for item in &items {
        let named = item.path.as_deref().or(item.name.as_deref());
        let playable = item.kind == MediaKind::Video
            && (matches!(item.mime.as_str(), "video/mp4" | "video/x-m4v" | "Video/QuickTime")
                || matches!(
                    named,
                    Some(
                        "clip.MOV"
                            | "dir/b.m4v"
                            | "C:\\clips\\c.mp4"
                            | "dir\\d.mp4"
                            | "/home/me/v.mp4"
                            | "C:\\v\\w.MOV"
                    )
                ));
        assert_eq!(media::is_playable_video(item), playable, "{item:?}");
        let name = match item.name.as_deref() {
            Some("C:\\clips\\c.mp4") => "c.mp4",
            Some("dir/b.m4v") => "b.m4v",
            None | Some("") => match item.kind {
                MediaKind::Image => "Image",
                MediaKind::Video => "Video",
                MediaKind::Other => "File",
            },
            Some(other) => other,
        };
        assert_eq!(media::media_name(item), name, "{item:?}");
        let file = expected_path(&item.uri).or_else(|| item.source.as_deref().and_then(expected_path));
        let local = item.path.as_deref().or(file);
        assert_eq!(media::media_path(item).as_deref(), local, "{item:?}");
        assert_eq!(media::media_file_key(item).as_deref(), local.map(key), "{item:?}");
        // In this corpus each non-file URI identifies different bytes. Local
        // draft paths must not split a gallery entry for the same source.
        sources.push(file.map_or_else(|| item.uri.to_string(), |path| key(path).to_owned()));
    }
    for _ in 0..200 {
        let picked: Vec<usize> = (0..rng.below(8)).map(|_| rng.below(items.len())).collect();
        let at = (!picked.is_empty() && rng.below(3) > 0).then(|| picked[rng.below(picked.len())]);
        let gallery: Vec<MediaItem> = picked.iter().map(|index| items[*index].clone()).collect();
        let (unique, index) = media::viewer_media(&gallery, at.map(|index| &items[index]));
        let mut seen = std::collections::HashSet::new();
        let firsts: Vec<_> = picked.iter().copied().filter(|i| seen.insert(sources[*i].as_str())).collect();
        let ids: Vec<_> = unique.iter().map(|i| &i.id).collect();
        assert_eq!(ids, firsts.iter().map(|i| &items[*i].id).collect::<Vec<_>>());
        let wanted = at
            .map_or(firsts.len().saturating_sub(1), |i| firsts.iter().position(|j| sources[*j] == sources[i]).unwrap());
        assert_eq!(index, wanted, "{picked:?} at {at:?}");
    }
}

/// Check IDs and source ordering against the raw wire fields, before decoding.
#[test]
fn collected_media_preserves_sources_and_filters_inaccessible_files() {
    let mut rng = Rng::new(11);
    let file = |rng: &mut Rng| {
        let mime = *rng.pick(MIMES);
        let mut value = json!({ "data": "QUJD", "mime": mime, "source": { "type": "inline" } });
        if rng.below(2) == 0 {
            value["name"] = json!(rng.pick(NAMES));
        }
        if rng.below(3) == 0 {
            value["mention"] = json!({ "text": "@a", "start": 0, "end": 2 });
        }
        if rng.below(4) == 0 {
            value["source"] = json!({ "type": "uri", "uri": rng.pick(URIS) });
        }
        value
    };
    let content = |rng: &mut Rng| {
        let mime = *rng.pick(MIMES);
        let uri = match rng.below(4) {
            0 => format!("data:{mime};base64,QUJD"),
            1 => format!("data:{mime};base64,"),
            2 => "media:".to_owned() + &"ab".repeat(32),
            _ => (*rng.pick(URIS)).to_owned(),
        };
        json!({ "type": "file", "uri": uri, "mime": mime, "name": rng.pick(NAMES) })
    };
    let messages: Vec<Value> = (0..300)
        .map(|index| match rng.below(3) {
            0 => {
                let mut value = user(&format!("msg_{index}"), 1000, "x");
                value["files"] = Value::Array((0..rng.below(4)).map(|_| file(&mut rng)).collect());
                value
            }
            1 => json!({
                "id": format!("msg_{index}"), "type": "assistant", "agent": "build", "model": { "id": "m", "providerID": "p" },
                "time": { "created": 2000, "completed": 3000 }, "finish": "stop",
                "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } }, "cost": 0,
                "content": (0..rng.below(3)).map(|part| json!({
                    "type": "tool", "id": format!("call_{part}"), "name": "screenshot", "time": { "created": 2000, "ran": 2000 },
                    "state": { "status": "completed", "input": {}, "content": (0..rng.below(3)).map(|_| content(&mut rng)).collect::<Vec<_>>() },
                })).collect::<Vec<_>>(),
            }),
            _ => {
                let file = rng.pick(&["/work/out/a.png", "C:\\work\\b.webp", "/tmp/c", "relative/d.png", "/elsewhere/e.gif"]);
                json!({
                    "id": format!("msg_{index}"), "type": "synthetic", "time": { "created": 4000 },
                    "text": format!("Generated. Saved image: {file} (12 KB). Done"),
                    "metadata": { "source": "experimental_image_generate", "state": *rng.pick(&["completed", "failed"]) },
                })
            }
        })
        .collect();
    let location: LocationRef = serde_json::from_value(json!({ "directory": "/work" })).unwrap();
    for (index, message) in messages.iter().enumerate() {
        let info: SessionMessageInfo = serde_json::from_value(message.clone()).unwrap();
        let local = index % 2 == 0;
        let actual: Vec<Value> = media::message_media(&info, Some(&location), local)
            .iter()
            .map(|item| json!([item.id, item.kind.label(), item.mime, &*item.uri, item.name, item.source]))
            .collect();
        let mut expected = Vec::new();
        let attachment = |file: &Value, id: String, uri: &str, source: Option<&str>| {
            let mime = file["mime"].as_str().unwrap();
            let kind = match expected_kind(mime, file["name"].as_str()) {
                MediaKind::Image => "image",
                MediaKind::Video => "video",
                MediaKind::Other => return None,
            };
            Some(json!([id, kind, mime, uri, file["name"], source]))
        };
        match message["type"].as_str().unwrap() {
            "user" => {
                let mut seen = std::collections::HashSet::new();
                for (i, file) in message["files"].as_array().unwrap().iter().enumerate() {
                    if file["source"]["type"] == "inline"
                        && file["mime"] == "image/png"
                        && file["mention"]["text"] == "@a"
                        && !seen.insert(file["name"].as_str())
                    {
                        continue;
                    }
                    let uri = format!("data:{};base64,QUJD", file["mime"].as_str().unwrap());
                    let source = file["source"]["uri"].as_str().filter(|uri| uri.starts_with("file:"));
                    expected.extend(attachment(file, format!("msg_{index}:file:{i}"), &uri, source));
                }
            }
            "assistant" => {
                for (part, tool) in message["content"].as_array().unwrap().iter().enumerate() {
                    for (i, file) in tool["state"]["content"].as_array().unwrap().iter().enumerate() {
                        let uri = file["uri"].as_str().unwrap();
                        if uri.starts_with("media:") || (uri.starts_with("data:") && !uri.ends_with(',')) {
                            expected.extend(attachment(file, format!("msg_{index}:tool:call_{part}:{i}"), uri, None));
                        }
                    }
                }
            }
            "synthetic" if message["metadata"]["state"] == "completed" => {
                let saved = message["text"]
                    .as_str()
                    .unwrap()
                    .split_once("Saved image: ")
                    .unwrap()
                    .1
                    .split_once(" (")
                    .unwrap()
                    .0;
                let file = match saved {
                    "/work/out/a.png" => Some(("image/png", "file:///work/out/a.png", "a.png")),
                    "C:\\work\\b.webp" if local => Some(("image/webp", "file:///C:/work/b.webp", "b.webp")),
                    "/tmp/c" if local => Some(("image/png", "file:///tmp/c", "c")),
                    "/elsewhere/e.gif" if local => Some(("image/gif", "file:///elsewhere/e.gif", "e.gif")),
                    _ => None,
                };
                if let Some((mime, uri, name)) = file {
                    expected.push(json!([format!("msg_{index}:generated"), "image", mime, uri, name, null]));
                }
            }
            _ => {}
        }
        assert_eq!(actual, expected, "{message}");
    }
}

const TOKENS: &[&str] = &[
    "see",
    "out.mp4",
    "./clips/a.MOV",
    "/abs/b.m4v",
    "~/c.mp4",
    "C:\\v\\d.mp4",
    "file:///tmp/e%20f.mp4",
    "file://host/g.mp4",
    "file:///README.md#.mp4",
    "FILE:///C:/x/y.mp4",
    "https://x.com/h.mp4",
    "*.mp4",
    "a?.mp4",
    "demo(1).mp4",
    "(i.mp4)",
    "**j.mp4**",
    "k.mp4.",
    "--output=l.mp4",
    "\\\\server\\share\\m.mp4",
    "media:n.mp4",
    "n.webm",
    "it's",
    "o.mp4,",
    "’p.mp4",
    "é.mp4",
    "q.mov。",
    "r.mp4…",
    "bad%ZZ.mp4",
    "s t.mp4",
    "-i",
    "x\\y.mp4",
    "//proto/rel.mp4",
    "a=b=c.mp4",
];

/// A generated line of a reply: tokens, some in backticks, quotes or links.
fn reply_line(rng: &mut Rng) -> String {
    let words: Vec<String> = (0..1 + rng.below(7))
        .map(|_| {
            let token = *rng.pick(TOKENS);
            match rng.below(9) {
                0 => format!("`{token} {}`", rng.pick(TOKENS)),
                1 => format!("\"{token}\""),
                2 => format!("'{token}'"),
                3 => format!("[label]({token})"),
                4 => format!("[label](<{token} {}>)", rng.pick(TOKENS)),
                5 => format!("[l]({token} \"title\")"),
                6 => format!("x\"{token}"),
                _ => token.to_owned(),
            }
        })
        .collect();
    words.join(*rng.pick(&[" ", "  ", "\t", ", "]))
}

/// Known examples pin URL decoding, path flavors and first-occurrence order.
#[test]
fn reply_mentions_use_local_paths_and_preserve_order_across_lines() {
    let text = "out.mp4 [clip](./clips/a.MOV) ~/c.mp4\nout.mp4 file:///tmp/e%20f.mp4 /abs/b.m4v";
    assert_eq!(
        media::mentioned_videos(text, "/work", Some("/home/me")),
        [
            ("/work/out.mp4".to_owned(), "video/mp4"),
            ("/work/clips/a.MOV".to_owned(), "video/quicktime"),
            ("/home/me/c.mp4".to_owned(), "video/mp4"),
            ("/tmp/e f.mp4".to_owned(), "video/mp4"),
            ("/abs/b.m4v".to_owned(), "video/x-m4v"),
        ]
    );
    assert_eq!(
        media::mentioned_videos(r"out.mp4 C:\v\d.mp4", r"C:\work", None),
        [(r"C:\work\out.mp4".to_owned(), "video/mp4"), (r"C:\v\d.mp4".to_owned(), "video/mp4"),]
    );
    for (text, dir) in [
        (r"out.mp4", r"\\wsl.localhost\Ubuntu\home"),
        (r"*.mp4 a?.mp4 ~/home.mp4 file://host/g.mp4 https://example.com/h.mp4 media:n.mp4 n.webm", "/work"),
        (r"\\server\share\m.mp4 //host/m.mp4", r"C:\work"),
    ] {
        assert!(media::mentioned_videos(text, dir, None).is_empty(), "{text}");
    }
    let mut rng = Rng::new(13);
    let cases: Vec<(String, &str, Option<&str>)> = (0..600)
        .map(|_| {
            let text = (0..1 + rng.below(3)).map(|_| reply_line(&mut rng)).collect::<Vec<_>>().join("\n");
            let directory = *rng.pick(&["/work", "C:\\work", "\\\\wsl.localhost\\Ubuntu\\home"]);
            (text, directory, (rng.below(2) == 0).then_some("/home/me"))
        })
        .collect();
    let mut named = 0;
    for (text, directory, home) in &cases {
        let actual = media::mentioned_videos(text, directory, *home);
        named += usize::from(actual.len() > 1);
        let mut seen = std::collections::HashSet::new();
        let expected: Vec<_> = text
            .lines()
            .flat_map(|line| media::mentioned_videos(line, directory, *home))
            .filter(|(path, _)| seen.insert(path.clone()))
            .collect();
        assert_eq!(actual, expected, "{text:?} in {directory}");
        for (file, mime) in &actual {
            assert!(!file.starts_with("\\\\") && !file.contains(['*', '?']), "{file} from {text}");
            assert_eq!(
                *mime,
                match file.rsplit('.').next().unwrap().to_ascii_lowercase().as_str() {
                    "mp4" => "video/mp4",
                    "mov" => "video/quicktime",
                    "m4v" => "video/x-m4v",
                    _ => panic!("invalid video path {file}"),
                }
            );
        }
    }
    assert!(named > cases.len() / 3, "only {named} replies name several videos");
}

/// A finished reply includes existing files once at their first part and mention index.
#[test]
fn reply_media_requires_completion_and_existing_videos() {
    let mut rng = Rng::new(17);
    let location = json!({ "directory": "/work" });
    let existing =
        ["/work/out.mp4", "/abs/b.m4v", "/work/clips/a.MOV", "/home/me/c.mp4", "/work/demo(1).mp4", "/work/s t.mp4"];
    let cases: Vec<Value> = (0..300)
        .map(|index| {
            let parts: Vec<Value> = (0..1 + rng.below(3))
                .map(|_| json!({ "type": "text", "id": "p", "text": reply_line(&mut rng) }))
                .collect();
            let mut time = json!({ "created": 2000 });
            if rng.below(4) > 0 {
                time["completed"] = json!(3000);
            }
            let message = json!({
                "id": format!("msg_{index}"), "type": "assistant", "agent": "build", "model": { "id": "m", "providerID": "p" },
                "time": time, "content": parts,
                "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } }, "cost": 0,
            });
            json!({ "messages": [message], "location": location, "home": "/home/me", "existing": existing })
        })
        .collect();
    let location: LocationRef = serde_json::from_value(location).unwrap();
    let exists = |file: &str, _: &LocationRef| existing.contains(&file);
    let mentioned = media::Mentioned { home: Some("/home/me"), exists: &exists };
    let mut shown = 0;
    for (index, case) in cases.iter().enumerate() {
        let raw = &case["messages"][0];
        let SessionMessageInfo::Assistant(message) = serde_json::from_value(raw.clone()).unwrap() else {
            unreachable!()
        };
        let actual = media::reply_media(&message, &location, &mentioned);
        let mut expected = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if raw["time"]["completed"].is_number() {
            for (part, item) in raw["content"].as_array().unwrap().iter().enumerate() {
                let paths = media::mentioned_videos(item["text"].as_str().unwrap(), "/work", Some("/home/me"));
                for (position, (file, mime)) in paths.into_iter().enumerate() {
                    if existing.contains(&file.as_str()) && seen.insert(file.clone()) {
                        let uri = format!("file://{}", file.replace(' ', "%20"));
                        let name = file.rsplit('/').next().unwrap().to_owned();
                        expected.push((format!("msg_{index}:text:{part}:{position}"), mime, uri, name));
                    }
                }
            }
        }
        assert_eq!(actual.len(), expected.len(), "{raw}");
        shown += usize::from(!actual.is_empty());
        for (item, (id, mime, uri, name)) in actual.iter().zip(expected) {
            assert_eq!(item.id, id);
            assert_eq!(item.mime, mime);
            assert_eq!(item.kind, MediaKind::Video);
            assert_eq!(&*item.uri, uri);
            assert_eq!(item.name.as_deref(), Some(name.as_str()));
            assert_eq!(item.location.as_ref(), Some(&location));
        }
    }
    assert!(shown > cases.len() / 4, "only {shown} replies show a video");
}

#[test]
fn duration_rollover_and_capped_posters() {
    use opencode_tui::media::tile::{format_duration, poster_time};
    for (seconds, clock, poster) in [
        (0.0, "0:00", 0.),
        (2.99, "0:03", 0.),
        (3.0, "0:03", 0.3),
        (59.5, "1:00", 5.95),
        (300., "5:00", 30.),
        (3599.5, "1:00:00", 30.),
        (3661.0, "1:01:01", 30.),
    ] {
        assert_eq!(format_duration(seconds), clock);
        assert!((poster_time(seconds) - poster).abs() < 1e-9);
    }
    for step in 0..400 {
        let seconds = f64::from(step) * 9.7 + f64::from(step % 7) * 0.31;
        let clock = format_duration(seconds);
        let total = seconds.round() as u64;
        let parts: Vec<_> = clock.split(':').collect();
        assert_eq!(parts.len(), 2 + usize::from(total >= 3600));
        assert!(parts[1..].iter().all(|s| s.len() == 2 && s.parse::<u64>().unwrap() < 60), "{clock}");
        assert_eq!(parts.iter().fold(0, |total, s| total * 60 + s.parse::<u64>().unwrap()), total);
        let poster = poster_time(seconds);
        let expected = if seconds < 3. { 0. } else { seconds.min(300.) / 10. };
        assert!((poster - expected).abs() < 1e-9, "{seconds}: {poster}");
    }
}

/// The byte budget retains the newest prefix. Temporary writes have their own grace period.
#[test]
fn pruning_keeps_recent_files_within_budget_and_young_temporary_files() {
    let mut rng = Rng::new(5);
    for _ in 0..20 {
        let dir = opencode_util::temp::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        let mut files = Vec::new();
        let mut expected = Vec::new();
        for index in 0..rng.below(12) {
            let temporary = rng.below(5) == 0;
            let name = if temporary { format!("f{index}.mp4.x.tmp") } else { format!("f{index}.mp4") };
            let size = rng.below(40);
            let age = *rng.pick(&[60, 3 * 3600, 2 * 86400, 9 * 86400]) + index as u64;
            let path = dir.path().join(&name);
            std::fs::write(&path, vec![0; size]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(now - Duration::from_secs(age))
                .unwrap();
            if temporary {
                if age <= 86_400 {
                    expected.push(name);
                }
            } else if age <= 7 * 86_400 {
                files.push((age, name, size));
            }
        }
        let bytes = rng.below(120);
        files.sort();
        let mut remaining = bytes;
        for (_, name, size) in files {
            if size > remaining {
                break;
            }
            expected.push(name);
            remaining -= size;
        }
        expected.sort();
        let limits = opencode_tui::media::files::Limits { bytes: bytes as u64, ..opencode_tui::media::files::LIMITS };
        opencode_tui::media::files::prune(dir.path(), limits, now);
        assert_eq!(listing(&dir), expected, "budget {bytes}");
    }
}

fn listing(dir: &TempDir) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// Try every possible prefix independently. A "+N more" tile takes ten cells
/// including its gap and padding, for the single-digit counts in this corpus.
#[test]
fn strip_fits_the_longest_prefix_beside_the_count() {
    let mut rng = Rng::new(3);
    for _ in 0..2000 {
        let items: Vec<_> = (0..1 + rng.below(9))
            .map(|id| {
                let mut tile = item(&mut rng, id);
                tile.kind = if rng.below(2) == 0 { MediaKind::Video } else { MediaKind::Image };
                tile
            })
            .collect();
        let width = rng.below(160) as u16;
        let height = 4 + rng.below(5) as u16;
        let sizes: Vec<_> = items
            .iter()
            .map(|item| if item.kind == MediaKind::Video { (height * 32 + 4) / 9 } else { height * 2 })
            .collect();
        let count = (1..=items.len())
            .rev()
            .find(|&n| sizes[..n].iter().sum::<u16>() + (n - 1) as u16 + if n < items.len() { 10 } else { 0 } <= width)
            .unwrap_or(1);
        let limit = width.saturating_sub(if count < items.len() { 10 } else { 0 }).max(4);
        let expected: Vec<_> = sizes[..count].iter().map(|&n| n.min(limit)).collect();
        assert_eq!(strip_tiles(&items, width, height), expected, "{width}x{height} {sizes:?}");
    }
}

/// Simulate multiple pan and zoom operations and check the projection in
/// source pixels, including clipping, integer rounding and the cursor anchor.
#[test]
fn zoom_and_pan_preserve_the_anchor_and_bound_the_crop() {
    use opencode_tui::media::zoom::{self, Geometry, Point, Size, View};
    let mut rng = Rng::new(43);
    let uniform =
        |rng: &mut Rng, low: f64, high: f64| low + (high - low) * (rng.below(1 << 20) as f64 / f64::from(1 << 20));
    let cases: Vec<(Geometry, View, f64, Vec<Value>)> = (0..400)
        .map(|_| {
            let source = Size { width: 1.0 + rng.below(3000) as f64, height: 1.0 + rng.below(2000) as f64 };
            let stage = Size { width: 1.0 + rng.below(200) as f64, height: 1.0 + rng.below(60) as f64 };
            let cell_aspect = *rng.pick(&[2.0, 2.1, 1.85, 2.5]);
            let view = View {
                zoom: uniform(&mut rng, 0.5, 40.0),
                x: uniform(&mut rng, -100.0, source.width + 100.0),
                y: uniform(&mut rng, -100.0, source.height + 100.0),
            };
            let steps = (0..1 + rng.below(8))
                .map(|_| match rng.below(3) {
                    0 => json!({ "dx": rng.below(101) as f64 - 50.0, "dy": rng.below(41) as f64 - 20.0 }),
                    _ => {
                        let factor = *rng.pick(&[1.5, 1.0 / 1.5, 1.25, 0.8, 2.0, 0.5]);
                        let point = (rng.below(3) > 0).then(|| {
                            json!({ "x": rng.below(stage.width as usize) as f64, "y": rng.below(stage.height as usize) as f64 })
                        });
                        json!({ "factor": factor, "point": point })
                    }
                })
                .collect();
            (Geometry { source, stage, cell_aspect }, view, *rng.pick(&[2.0, 8.0, 9.6, 10.0, 12.5]), steps)
        })
        .collect();
    let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-8 * b.abs().max(1.), "{a} != {b}");
    for (geometry, view, pixels, steps) in cases {
        let Geometry { source, stage, cell_aspect } = geometry;
        let fit_x = stage.width / source.width;
        let fit_y = stage.height * cell_aspect / source.height;
        let fit = fit_x.min(fit_y);
        close(zoom::fill_zoom(geometry), (fit_x.max(fit_y) / fit).min(32.));
        close(zoom::actual_zoom(geometry, pixels), (1. / (pixels * fit)).clamp(1., 32.));
        let mut current = view;
        for step in steps {
            let old = zoom::layout_view(geometry, current);
            let (level, x, y) = if let Some(factor) = step["factor"].as_f64() {
                let at = step["point"]
                    .as_object()
                    .map(|point| Point { x: point["x"].as_f64().unwrap(), y: point["y"].as_f64().unwrap() });
                let pivot = at.unwrap_or(Point { x: stage.width / 2., y: stage.height / 2. });
                let level = (old.view.zoom * factor).clamp(1., 32.);
                let anchor = zoom::source_point(&old, pivot, source);
                current = zoom::zoom_at(geometry, current, factor, at);
                (
                    level,
                    anchor.x + (stage.width / 2. - pivot.x - 0.5) / (level * fit),
                    anchor.y + (stage.height / 2. - pivot.y - 0.5) * cell_aspect / (level * fit),
                )
            } else {
                let dx = step["dx"].as_f64().unwrap();
                let dy = step["dy"].as_f64().unwrap();
                current = zoom::pan_by(geometry, current, dx, dy);
                (old.view.zoom, old.view.x - dx / old.scale, old.view.y - dy * cell_aspect / old.scale)
            };
            let next = zoom::layout_view(geometry, current);
            close(next.view.zoom, level);
            close(next.scale, level * fit);
            let crop = next.crop;
            let rect = next.rect;
            let fitted = (stage.width / crop.width).min(stage.height * cell_aspect / crop.height);
            for (source, stage, aspect, target, center, start, len, pos, cells) in [
                (source.width, stage.width, 1., x, next.view.x, crop.left, crop.width, rect.left, rect.width),
                (
                    source.height,
                    stage.height,
                    cell_aspect,
                    y,
                    next.view.y,
                    crop.top,
                    crop.height,
                    rect.top,
                    rect.height,
                ),
            ] {
                let extent = (stage * aspect / next.scale).min(source);
                close(center, target.max(extent / 2.).min(source - extent / 2.));
                assert!(start >= 0. && len >= 1. && start + len <= source, "{geometry:?} {next:?}");
                assert!(pos >= 0. && cells >= 1. && pos + cells <= stage, "{geometry:?} {next:?}");
                assert!([start, len, pos, cells].iter().all(|n| n.fract() == 0.));
                assert!((len - extent.max(1.)).abs() <= 0.50000001);
                assert!((start + len / 2. - center).abs() <= 0.50000001);
                assert!((cells - (len * fitted / aspect).max(1.)).abs() <= 0.50000001);
                assert_eq!(pos, ((stage - cells) / 2.).floor());
            }
        }
    }
}

#[test]
fn image_protocols_respect_forced_modes_tmux_and_pixel_size() {
    use opencode_tui::media::resolve_protocol;
    use opentui::native::ImageProtocol::{Auto, Blocks as B, Kitty as K, Sixel as S};
    // In ascending bit order: tmux, Kitty, Sixel, pixel dimensions.
    let auto = [B, B, K, B, B, B, K, B, B, B, K, B, S, B, K, B];
    for (bits, wanted) in auto.into_iter().enumerate() {
        let [tmux, kitty, sixel, resolution] = [0, 1, 2, 3].map(|bit| bits & (1 << bit) != 0);
        for (mode, expected) in [(Auto, wanted), (B, B), (K, K), (S, if resolution { S } else { B })] {
            assert_eq!(resolve_protocol(mode, tmux, kitty, sixel, resolution), expected, "{bits:04b} {mode:?}");
        }
    }
}

/// A tile's poster state follows where the tile is, whatever moves it: here only the height of a box above it, which
/// scrolls nothing and resizes no tile. Each tile is near the screen exactly when it is within half a screen of it.
#[test]
fn posters_follow_a_tile_moved_without_a_scroll_or_resize() {
    use opencode_tui::media::tile::Strip;
    let app = TestApp::new(60, 20);
    let tui =
        support::mount_empty(&app, support::component_info(json!({ "experimental": { "rich_media": true } })), None);
    let spacer = View::new(app.app()).height(0).shrink(0.0);
    let strip = Strip::new(&tui);
    let video = MediaItem {
        id: "v".into(),
        kind: MediaKind::Video,
        mime: "video/mp4".into(),
        uri: format!("data:video/mp4;base64,{}", fixture("video-only.mp4")).into(),
        name: Some("v.mp4".into()),
        path: None,
        source: None,
        location: None,
    };
    let height = 4;
    strip.update(std::rc::Rc::new(vec![video]), 60, height, std::rc::Rc::new(|_, _| {}));
    let column = View::new(app.app())
        .absolute()
        .position(Edge::Left, 0)
        .position(Edge::Top, 0)
        .width(Length::percent(100.0))
        .z_index(5000)
        .column()
        .child(&spacer)
        .child(strip.root());
    app.app().root().add(&column);
    let mut rng = Rng::new(47);
    for _ in 0..40 {
        let top = rng.below(60) as i32;
        spacer.height(top as u16);
        // The frame lays the box out and finds the tile moved; the next places it.
        app.render();
        app.render();
        let near = top < 20 + 10 && top + i32::from(height) > -10;
        assert_eq!(tui.media.posters_shown(), usize::from(near), "a tile at row {top}");
    }
}

/// With rich media on, Kitty images go through files; turning it off brings back the transport asked for before.
#[test]
fn rich_media_asks_for_the_kitty_file_transport() {
    use opentui::native::KittyImageTransport;
    let app = TestApp::new(60, 20);
    let tui = support::mount_empty(&app, support::component_info(json!({})), None);
    let before = tui.app.kitty_image_transport_status().requested;
    let mut rng = Rng::new(53);
    for _ in 0..12 {
        let on = rng.below(2) == 0;
        // Without a config file, a settings write applies at once.
        opencode_tui::dialogs::settings::update(&tui, move |draft| {
            opencode_tui::dialogs::settings::set_path(draft, &["experimental", "rich_media"], json!(on));
        });
        let requested = tui.app.kitty_image_transport_status().requested;
        assert_eq!(requested, if on { KittyImageTransport::File } else { before }, "rich media {on}");
    }
}

/// A click on any column seeks to a time whose playhead is that column, the ends are the start and the end, and
/// later columns are later times.
#[test]
fn every_seek_bar_column_lands_under_the_pointer() {
    for width in 2..=200u16 {
        for duration in [0.5, 3.0, 61.25, 3600.0] {
            let times: Vec<f64> = (0..width).map(|column| time_at(column, width, duration)).collect();
            assert_eq!(times[0], 0.0);
            assert_eq!(times[usize::from(width) - 1], duration);
            assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{width} {duration}");
            for (column, time) in (0..width).zip(&times) {
                assert_eq!(head(*time, width, duration), column, "{width} {duration}");
            }
        }
    }
}

/// The seek throttle never runs the same time twice in a row, runs pushes at least 120 ms apart, and always lands
/// the last time pushed.
#[test]
fn the_seek_throttle_keeps_its_contract() {
    let mut rng = Rng::new(9);
    for _ in 0..50 {
        let app = TestApp::new(10, 2);
        let runs: std::rc::Rc<std::cell::RefCell<Vec<(std::time::Instant, f64)>>> = Default::default();
        let (log, clock) = (runs.clone(), app.app().clone());
        let throttle = Throttle::new(app.app(), Duration::ZERO, move |time| log.borrow_mut().push((clock.now(), time)));
        let mut last = None;
        for _ in 0..40 {
            let time = f64::from(rng.below(6) as u32);
            match rng.below(4) {
                0 => {
                    throttle.flush(time);
                    last = Some(time);
                }
                _ => {
                    throttle.push(time);
                    last = Some(time);
                }
            }
            app.advance(Duration::from_millis(rng.below(150) as u64));
        }
        app.advance(Duration::from_secs(1));
        let runs = runs.borrow();
        assert!(runs.windows(2).all(|pair| pair[0].1 != pair[1].1), "a repeat: {runs:?}");
        assert_eq!(runs.last().map(|run| run.1).or(last), last, "the last push did not land");
    }
}

/// A scroll, a resize, the viewer, or time passing.
#[derive(Clone, Debug)]
enum Step {
    Scroll(bool),
    Resize(u16),
    Viewer(bool),
    Wait(u64),
    /// Rests the pointer on a tile on screen, which plays it.
    Hover,
}

struct Posters;

impl Model for Posters {
    type Command = Step;

    fn generate(&self, rng: &mut Rng, steps: usize) -> Vec<Step> {
        (0..steps)
            .map(|_| match rng.below(6) {
                0 => Step::Resize(20 + rng.below(40) as u16),
                1 => Step::Viewer(rng.below(2) == 0),
                2 => Step::Wait(rng.below(3000) as u64),
                3 => Step::Hover,
                _ => Step::Scroll(rng.below(2) == 0),
            })
            .collect()
    }

    fn run(&self, steps: &[Step]) -> Option<Failure> {
        let video = base64::engine::general_purpose::STANDARD.decode(fixture("video-only.mp4")).unwrap();
        // Bytes after the end make each its own file, with a still of its own.
        let clip =
            |index: usize| base64::engine::general_purpose::STANDARD.encode([&video[..], &vec![0; index]].concat());
        let tools = (0..8).map(|index| {
            tool(&format!("call_{index}"), vec![file(&format!("v{index}.mp4"), "video/mp4", &clip(index))])
        });
        let (h, _home) = open(100, 30, user("msg_1", 1000, "Record"), tools.collect(), rich());
        h.wait_for("screenshot");
        let fail = |site, step, detail: String| Some(Failure { property: "stills", site, step, detail });
        for (index, step) in steps.iter().enumerate() {
            match step {
                Step::Scroll(down) => h.app.scroll(50, 10, *down),
                Step::Resize(rows) => h.app.resize(100, *rows),
                Step::Viewer(true) => {
                    opencode_tui::media::viewer::open(&h.tui, vec![media_item()], 0, Default::default())
                }
                Step::Viewer(false) => opencode_tui::media::viewer::close(&h.tui),
                Step::Wait(ms) => h.app.advance(Duration::from_millis(*ms)),
                Step::Hover => {
                    let (x, y) = support::at(&h.app.text(), "▶").unwrap_or((99, 29));
                    h.app.hover(x + 3, y.saturating_sub(1));
                    h.app.advance(Duration::from_millis(400));
                    // A tile that became active plays once its file is found.
                    let media = &h.tui.media;
                    h.wait("the tile did not play", || media.active().is_none() || media.tile_decoders() > 0);
                }
            }
            h.app.render();
            // One reads a still, and one more may play.
            let open = h.tui.media.tile_decoders();
            if open > 2 {
                return fail("cap", index, format!("{open} decoders"));
            }
        }
        // Once nothing plays, every tile near the screen gets its still, one at a time, and then no decoder is left.
        opencode_tui::media::viewer::close(&h.tui);
        h.app.hover(99, 29);
        let media = &h.tui.media;
        let settled = || (media.tile_decoders(), media.stills_shown(), media.posters_shown());
        let done = h.app.wait_until(support::WAIT, || {
            h.app.advance(Duration::from_millis(50));
            h.app.render();
            let (open, shown, near) = settled();
            open == 0 && shown == near
        });
        let (open, shown, near) = settled();
        (!done).then(|| Failure {
            property: "stills",
            site: "settled",
            step: steps.len(),
            detail: format!("{open} decoders, {shown} stills for {near} tiles"),
        })
    }
}

pub(crate) fn media_item() -> MediaItem {
    MediaItem {
        id: "x".into(),
        kind: MediaKind::Image,
        mime: "image/png".into(),
        uri: format!("data:image/png;base64,{}", fixture("image.png")).into(),
        name: Some("x.png".into()),
        path: None,
        source: None,
        location: None,
    }
}

/// Whatever the scrolling, resizing and viewer, the inline tiles open at most two decoders at once, and once nothing
/// plays and nothing new is near the screen, none; every tile near the screen then shows its still.
#[test]
fn tile_decoders_stay_bounded_whatever_the_scroll_and_the_viewer() {
    model::check(&Posters, 4, 12);
}

/// A click on a tile opens the viewer over the session's media, at the clicked item, each file once.
#[test]
fn a_tile_opens_the_viewer_over_the_session_media() {
    let png = fixture("image.png");
    let mut prompt = user("msg_1", 1000, "Look at this");
    prompt["files"] =
        json!([{ "data": png, "mime": "image/png", "name": "photo.png", "source": { "type": "inline" } }]);
    let dot = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
    // The same picture again is one file, so the gallery has three.
    let shots = tool(
        "call_1",
        vec![
            file("clip.mp4", "video/mp4", &fixture("video-only.mp4")),
            file("shot.png", "image/png", dot),
            file("again.png", "image/png", &png),
        ],
    );
    let (h, _home) = open(100, 40, prompt, vec![shots], rich());
    h.wait_for("▶ 0:0");
    let (x, y) = h.find("▶ 0:0");
    h.app.click(x, y);
    let screen = h.wait_for("2 of 3");
    assert!(screen.contains("clip.mp4"), "{screen}");
    // Keys that would leave the session or change its panes do nothing behind the viewer, and shift and an arrow seek
    // the video.
    let (sidebar, mode) = (h.tui.frame.sidebar_shown(), h.tui.keymap.mode());
    ["n", "t", "b", "down", "up"].into_iter().for_each(|key| h.leader(key));
    h.app.press("shift+right");
    h.app.render();
    assert!(matches!(&*h.tui.route(), Route::Session { .. }) && h.app.text().contains("2 of 3"), "{}", h.app.text());
    assert_eq!((h.tui.frame.sidebar_shown(), h.tui.keymap.mode()), (sidebar, mode));
    // An arrow moves off the video and keeps the cards; a narrower terminal replaces them with narrower ones, and
    // frees them.
    let marker = std::rc::Rc::new(());
    support::mark_at(&h.app, "▶", 2, &marker);
    h.app.press("right");
    h.wait_for("3 of 3");
    assert!(std::rc::Rc::strong_count(&marker) > 1, "the card was built again");
    h.app.resize(40, 40);
    h.wait("the old cards stayed", || std::rc::Rc::strong_count(&marker) == 1);
    h.app.press("escape");
    h.wait("Escape closes the viewer", || !h.tui.media.viewer_open());
}

/// A finished reply's text shows the server videos it names, once a listing finds them, and `<leader>i` opens the
/// viewer over the session's media at its last item, or over the draft's attachments once it has some.
#[test]
fn a_reply_shows_the_videos_it_names_and_the_viewer_lists_them() {
    let reply = json!({
        "id": "msg_2", "type": "assistant", "agent": "build", "model": { "id": "m", "providerID": "p" },
        "time": { "created": 2000, "completed": 3000 }, "finish": "stop",
        "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } }, "cost": 0,
        "content": [{ "type": "text", "id": "t", "text": "Rendered `out/clip.mp4` and out/missing.mp4." }],
    });
    let messages = [user("msg_1", 1000, "Render it"), reply];
    let fake = Fake::new(move |seen| {
        let path = format!("/api/session/{ID}");
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/api/session") => (200, json!({ "data": [], "cursor": {} })),
            ("GET", p) if p == path => (200, json!({ "data": support::session(ID, "Media") })),
            ("GET", p) if p == format!("{path}/message") => {
                (200, json!({ "data": messages.iter().rev().cloned().collect::<Vec<_>>(), "cursor": {} }))
            }
            ("GET", "/api/fs/list") => (
                200,
                json!({ "location": { "directory": "/work" }, "data": [{ "path": "out/clip.mp4", "type": "file" }] }),
            ),
            _ => support::base(seen, "/work"),
        }
    });
    let home = opencode_util::temp::tempdir().unwrap();
    let deps = Deps {
        config: support::config(Info { animations: Some(false), ..rich() }),
        route: Route::Session { id: opencode_api::generated::SessionID(ID.into()) },
        roots: support::roots(support::paths(home.path()), "test"),
        ..support::deps(Arc::new(fake))
    };
    let h = support::mount(100, 30, deps);
    let screen = h.wait_for("video · clip.mp4");
    assert!(!screen.contains("missing.mp4 ") && screen.contains("Rendered"), "{screen}");
    h.leader("i");
    let screen = h.wait_for("1 of 1");
    assert!(screen.contains("clip.mp4"), "{screen}");
    h.app.press("escape");
    h.app.paste(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/all/fixtures/media/image.png"));
    h.wait("no attachment", || h.text().contains("[Image 1]"));
    h.leader("i");
    let screen = h.wait_for("1 of 1");
    assert!(screen.contains("image.png"), "{screen}");
}

/// The PiP is a third of the width within 24 to 48 cells and at least two video rows, and wherever it is dragged, it
/// stays on a screen it fits on.
#[test]
fn the_pip_stays_on_screen_wherever_it_is_dragged() {
    use opencode_tui::media::pip::{place, size};
    let mut rng = Rng::new(19);
    for _ in 0..20_000 {
        let screen = (1 + rng.below(240) as u16, 1 + rng.below(90) as u16);
        let aspect = *rng.pick(&[16.0 / 9.0, 4.0 / 3.0, 1.0, 9.0 / 16.0, 21.0 / 9.0]);
        let (width, rows) = size(screen, aspect, *rng.pick(&[2.0, 2.2, 1.8]));
        assert!(width <= screen.0.max(1) && (width >= screen.0.min(24)) && width <= 48, "{width} in {screen:?}");
        assert!(rows >= 2 && rows <= (screen.1 / 2).max(2), "{rows} in {screen:?}");
        let moved = (rng.below(3) > 0).then(|| (rng.below(600) as i32 - 300, rng.below(200) as i32 - 100));
        let (left, top) = place(screen, (width, rows), moved);
        if width <= screen.0 {
            assert!(left + width <= screen.0, "{left}+{width} past {screen:?}");
        }
        if rows + 2 <= screen.1 {
            assert!(top + rows + 2 <= screen.1, "{top}+{rows} past {screen:?}");
        }
        if let Some((x, y)) = moved {
            let inside = |value: i32, low: i32, high: i32| low <= value && value <= high;
            if inside(x, 0, i32::from(screen.0) - i32::from(width)) {
                assert_eq!(i32::from(left), x, "a drag inside the screen moves it there");
            }
            if inside(y, 0, i32::from(screen.1) - i32::from(rows) - 2) {
                assert_eq!(i32::from(top), y, "a drag inside the screen moves it there");
            }
        }
    }
}

/// A press on a PiP control is its click: dragging from it moves no window.
#[test]
fn a_press_on_a_pip_control_drags_nothing() {
    let video = file("clip.mp4", "video/mp4", &fixture("video-only.mp4"));
    let (h, _home) = open(100, 40, user("msg_1", 1000, "Clip"), vec![tool("call_1", vec![video])], rich());
    h.wait_for("▶ 0:0");
    let item = opencode_tui::media::gallery(&h.tui, &opencode_api::generated::SessionID(ID.into()));
    let playback = opencode_tui::media::viewer::Playback { playing: Some(false), ..Default::default() };
    opencode_tui::media::pip::open(&h.tui, item[0].clone(), playback);
    for control in ["⤢", "✕"] {
        let (grip, _) = h.find("⠿");
        let (x, y) = h.find(control);
        h.app.drag((x, y), (x.saturating_sub(30), y.saturating_sub(10)));
        h.app.render();
        assert_eq!(h.find("⠿").0, grip, "a press on {control} dragged the PiP");
    }
}

/// A video moved from the viewer to the PiP and back keeps its sound and loop settings, and the viewer and the PiP
/// are never both open.
#[test]
fn a_video_keeps_its_settings_through_the_pip() {
    let (h, _home) = open(
        100,
        40,
        user("msg_1", 1000, "Clip"),
        vec![tool("call_1", vec![file("clip.mp4", "video/mp4", &fixture("video-only.mp4"))])],
        rich(),
    );
    h.wait_for("▶ 0:0");
    let mut rng = Rng::new(23);
    for _ in 0..4 {
        h.dispatch("session.media.view");
        // The viewer hands only a loaded video to the PiP; its transport row shows once the video has loaded.
        h.wait_for("↻");
        let (muted, looping) = (rng.below(2) == 0, rng.below(2) == 0);
        if muted {
            h.app.press("m");
        }
        if looping {
            h.app.press("l");
        }
        h.app.press("p");
        assert!(h.app.wait_until(support::WAIT, || h.tui.media.pip_open() && !h.tui.media.viewer_open()));
        h.wait_for("⠿ clip.mp4");
        h.dispatch("media.pip.expand");
        assert!(h.app.wait_until(support::WAIT, || h.tui.media.viewer_open() && !h.tui.media.pip_open()));
        h.wait_for("1 of 1");
        let settings = h.tui.media.viewer_settings().unwrap();
        assert_eq!(settings, (muted, looping), "after the PiP");
        h.app.press("escape");
        assert!(h.app.wait_until(support::WAIT, || !h.tui.media.viewer_open()));
    }
}

/// Local paths and server origins survive persistence. Inline bytes get a
/// content-addressed file, deduplicated across attachments and restarts.
#[test]
fn prompt_media_keeps_origins_and_stores_bytes_by_content() {
    let mut rng = Rng::new(29);
    let videos = ["AAAA", "AAEC", "ZGF0YQ=="];
    for _ in 0..40 {
        let files: Vec<Value> = (0..1 + rng.below(4))
            .map(|_| match rng.below(6) {
                0 => {
                    let mut file = json!({ "uri": "file:///srv/a.mp4", "mime": "video/mp4" });
                    match rng.below(3) {
                        0 => file["server"] = json!("http://old:1"),
                        1 => file["server"] = Value::Null,
                        _ => {}
                    }
                    file
                }
                1 => json!({ "uri": "file:///srv/b.mp4", "mime": "video/mp4", "mention": { "text": "@b" } }),
                2 => {
                    let mime = *rng.pick(&["video/mp4", "video/quicktime", "video/x-odd+1", "VIDEO/MP4"]);
                    let mut file = json!({ "uri": format!("data:{mime};base64,{}", rng.pick(&videos)), "mime": mime });
                    match rng.below(3) {
                        0 => file["path"] = json!("/home/me/clip.mp4"),
                        1 => file["path"] = json!(""),
                        _ => {}
                    }
                    file
                }
                3 => json!({ "uri": "data:image/png;base64,iVBO", "mime": "image/png" }),
                4 => {
                    json!({ "uri": "file:///home/me/kept.mov", "path": "/home/me/kept.mov", "mime": "video/quicktime" })
                }
                _ => json!({ "uri": "data:video/mp4,notbase64", "mime": "video/mp4" }),
            })
            .collect();
        let prompt = json!({ "text": "x", "pasted": [], "files": files });
        let state = opencode_util::temp::tempdir().unwrap();
        let dir = state.path().join("prompt-media");
        let server = "http://127.0.0.1:4096";
        let actual = opencode_tui::prompt::media::persistable(&prompt, state.path(), server);
        let mut expected = prompt.clone();
        let mut names = std::collections::BTreeSet::new();
        for f in expected["files"].as_array_mut().unwrap() {
            let uri = f["uri"].as_str().unwrap().to_owned();
            if uri == "file:///srv/a.mp4" && f["server"].is_null() {
                f["server"] = json!(server);
            }
            let Some((tag, data)) = uri.split_once(";base64,") else { continue };
            let extension = match tag {
                "data:video/mp4" => "mp4",
                "data:video/quicktime" => "mov",
                "data:video/x-odd+1" => "x-odd+1",
                "data:image/png" => "png",
                "data:VIDEO/MP4" => continue,
                _ => panic!("unexpected data URI {tag}"),
            };
            let path = match f["path"].as_str() {
                Some("") => continue,
                Some(path) => std::path::PathBuf::from(path),
                None => {
                    let hash = match data {
                        "AAAA" => "709e80c88487a2411e1ee4dfb9f22a861492d20c4765150c0c794abd70f8147c",
                        "AAEC" => "ae4b3280e56e2faf83f414a6e3dabe9d5fbe18976544c05fed121accb85b53fc",
                        "ZGF0YQ==" => "3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7",
                        "iVBO" => "449ba17f2a44989a58050282f82fec8663b84f57a6a443d3750033a0c02f8be9",
                        _ => panic!("unexpected payload"),
                    };
                    let name = format!("{hash}.{extension}");
                    let path = dir.join(&name);
                    assert_eq!(
                        std::fs::read(&path).unwrap(),
                        base64::engine::general_purpose::STANDARD.decode(data).unwrap()
                    );
                    names.insert(name);
                    path
                }
            };
            if let Ok(url) = url::Url::from_file_path(&path) {
                f["uri"] = json!(url.as_str());
                f["path"] = json!(path);
            }
        }
        assert_eq!(actual, expected, "{prompt}");
        assert_eq!(opencode_tui::prompt::media::persistable(&actual, state.path(), server), expected);
        let written = if dir.exists() {
            std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
        } else {
            std::collections::BTreeSet::new()
        };
        assert_eq!(written, names, "{prompt}");
    }
}

#[test]
fn prompt_media_pruning_keeps_referenced_young_and_unverifiable_files() {
    let mut rng = Rng::new(31);
    for _ in 0..20 {
        let dir = opencode_util::temp::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        let names: Vec<String> = (0..rng.below(6)).map(|index| format!("{index:064}.mp4")).collect();
        let named: Vec<&String> = names.iter().filter(|_| rng.below(2) == 0).collect();
        let history = named.iter().map(|name| format!("{{\"text\":\"{name}\",\"pasted\":[]}}\n")).collect::<String>();
        let stash_file = rng.below(3);
        {
            let media = dir.path().join("prompt-media");
            std::fs::create_dir_all(&media).unwrap();
            for (index, name) in names.iter().enumerate() {
                let file = media.join(name);
                std::fs::write(&file, b"v").unwrap();
                let age = if index % 2 == 0 { Duration::from_secs(2 * 86400) } else { Duration::from_secs(3600) };
                std::fs::File::options().write(true).open(&file).unwrap().set_modified(now - age).unwrap();
            }
            std::fs::write(dir.path().join("prompt-history.jsonl"), &history).unwrap();
            match stash_file {
                0 => std::fs::write(dir.path().join("prompt-stash.jsonl"), "").unwrap(),
                1 => std::fs::create_dir(dir.path().join("prompt-stash.jsonl")).unwrap(),
                _ => {}
            }
        }
        opencode_tui::prompt::media::prune_prompt_media(dir.path(), now);
        let expected: Vec<_> = names
            .iter()
            .enumerate()
            .filter_map(|(i, name)| (stash_file == 1 || i % 2 != 0 || named.contains(&name)).then_some(name.clone()))
            .collect();
        let mut left: Vec<String> = std::fs::read_dir(dir.path().join("prompt-media"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, expected, "names {names:?}, history names {named:?}, stash {stash_file}");
    }
}

/// Inline data can be sent directly. A local file needs rereading; a remote file must have the right origin.
#[test]
fn submission_drops_unread_local_files_and_foreign_remote_files() {
    let mut rng = Rng::new(37);
    let server = "http://127.0.0.1:4096";
    let files: Vec<Value> = (0..300)
        .map(|_| {
            let mut file = json!({ "uri": rng.pick(&["file:///a.mp4", "data:video/mp4;base64,AA", "file:///b.png"]) });
            match rng.below(3) {
                0 => file["path"] = json!("/p/a.mp4"),
                1 => file["path"] = json!(""),
                _ => {}
            }
            match rng.below(4) {
                0 => file["server"] = json!(server),
                1 => file["server"] = json!("http://other:1"),
                2 => file["server"] = json!(""),
                _ => {}
            }
            file
        })
        .collect();
    // Without rich media there is no server to compare with, and a recalled server file goes as it is.
    for (local, server) in [(true, Some(server)), (false, Some(server)), (true, None), (false, None)] {
        for file in &files {
            let foreign =
                matches!((local,server,file["server"].as_str()),(false,Some(current),Some(origin)) if current!=origin);
            let reject = file["uri"] != "data:video/mp4;base64,AA" && (file["path"] == "/p/a.mp4" || foreign);
            let (actual, dropped) = opencode_tui::prompt::media::sendable(&json!({"files":[file]}), local, server);
            assert_eq!(dropped.len(), usize::from(reject), "{file} local {local} server {server:?}");
            assert_eq!(actual["files"], if reject { json!([]) } else { json!([file]) });
        }
    }
}

/// Quoted paths and file URLs are accepted together. The first item that takes
/// the whole paste over budget determines whether to report an oversized video.
#[test]
fn pasted_files_share_one_size_limit() {
    use opencode_ui::prompt_input::attach::{self, MAX_LOCAL_ATTACHMENT_BYTES as LIMIT, Resolved};
    let dir = opencode_util::temp::tempdir().unwrap();
    let files = [
        ("near.mp4", LIMIT - 1),
        ("at.mov", LIMIT),
        ("over.m4v", LIMIT + 1),
        ("half.mp4", LIMIT / 2),
        ("half.MOV", LIMIT / 2 + 1),
        ("less.m4v", LIMIT / 2 - 1),
        ("few.mp4", 2),
        ("few.png", 2),
        ("few.svg", 3),
        ("few.pdf", 3),
        ("big.png", LIMIT + 1),
        ("notes.txt", 10),
    ];
    for (name, size) in files {
        std::fs::File::create(dir.path().join(name)).unwrap().set_len(size).unwrap();
    }
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let names: Vec<&str> = files.iter().map(|(name, _)| *name).chain(["missing.mp4"]).collect();
    let mut rng = Rng::new(41);
    let mut seen = [0; 3];
    for _ in 0..60 {
        let mut picks = Vec::new();
        let text = (0..1 + rng.below(3))
            .map(|_| {
                let name = *rng.pick(&names);
                picks.push(name);
                let file = path(name);
                match rng.below(3) {
                    0 => format!("'{file}'"),
                    1 => url::Url::from_file_path(&file).unwrap().to_string(),
                    _ if file.contains(char::is_whitespace) => format!("'{file}'"),
                    _ => file,
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let video = rng.below(3) > 0;
        let is_video = |name: &str| matches!(name.rsplit('.').next().unwrap(), "mp4" | "MOV" | "mov" | "m4v");
        let valid = picks.iter().all(|name| !matches!(*name, "missing.mp4" | "notes.txt"));
        let sizes: Vec<_> =
            picks.iter().map(|name| files.iter().find(|(n, _)| n == name).map_or(0, |(_, n)| *n)).collect();
        let over = (0..picks.len()).find(|&i| sizes[..=i].iter().sum::<u64>() > LIMIT);
        let expected_over = over.filter(|&i| valid && is_video(picks[i])).map(|i| path(picks[i]));
        let named = attach::oversized_video(&text, cfg!(windows));
        assert_eq!(named, expected_over, "{picks:?}");
        let allowed = valid && over.is_none() && (video || !picks.iter().any(|name| is_video(name)));
        let actual = attach::resolve(&text, cfg!(windows), video);
        assert_eq!(actual.is_some(), allowed, "{picks:?} with video {video}");
        seen[if named.is_some() {
            2
        } else if allowed {
            1
        } else {
            0
        }] += 1;
        if let Some(attached) = actual {
            assert_eq!(attached.len(), picks.len());
            for ((item, name), size) in attached.into_iter().zip(picks).zip(sizes) {
                match item {
                    Resolved::Text { filename, content } => {
                        assert_eq!(name, "few.svg");
                        assert_eq!(filename, name);
                        assert_eq!(content.len() as u64, size);
                    }
                    Resolved::File { filename, uri, path: local } => {
                        assert_ne!(name, "few.svg");
                        assert_eq!(filename, name);
                        assert_eq!(local, path(name));
                        assert_eq!(uri.starts_with("data:video/"), is_video(name));
                        assert_eq!(attach::data_uri(&uri).unwrap().len() as u64, size);
                    }
                }
            }
        }
    }
    // The pastes reach every outcome: text, attached, and text naming a video over the limit.
    assert!(seen.iter().all(|count| *count > 0), "{seen:?}");
}

fn file(name: &str, mime: &str, data: &str) -> Value {
    json!({ "type": "file", "uri": format!("data:{mime};base64,{data}"), "mime": mime, "name": name })
}

fn tool(id: &str, content: Vec<Value>) -> Value {
    json!({
        "type": "tool", "id": id, "name": "screenshot", "time": { "created": 2000, "ran": 2000, "completed": 2100 },
        "state": { "status": "completed", "input": {}, "content": content },
    })
}

/// A session whose second message is an assistant reply with `tools`, under `info`.
fn open(width: u16, height: u16, first: Value, tools: Vec<Value>, info: Info) -> (Harness, TempDir) {
    let reply = json!({
        "id": "msg_2", "type": "assistant", "agent": "build", "model": { "id": "m", "providerID": "p" },
        "time": { "created": 2000, "completed": 3000 }, "content": tools, "finish": "stop",
        "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } }, "cost": 0,
    });
    let messages = json!([reply, first]);
    let (h, home, _) = mount(width, height, info, move |seen| {
        seen.path.ends_with("/message").then(|| json!({ "data": messages, "cursor": {} }))
    });
    (h, home)
}

/// The session `ID`, under `info`, whose messages `read` answers, and the requests it got.
fn mount(
    width: u16,
    height: u16,
    info: Info,
    read: impl Fn(&support::Seen) -> Option<Value> + Send + Sync + 'static,
) -> (Harness, TempDir, support::Log) {
    let fake = Fake::new(move |seen| match seen.path.as_str() {
        "/api/session" => (200, json!({ "data": [], "cursor": {} })),
        path if path == format!("/api/session/{ID}") => (200, json!({ "data": support::session(ID, "Media") })),
        path if path.starts_with(&format!("/api/session/{ID}/")) => {
            read(seen).map_or_else(|| support::base(seen, "/work"), |data| (200, data))
        }
        _ => support::base(seen, "/work"),
    });
    let (home, log) = (opencode_util::temp::tempdir().unwrap(), fake.log());
    let deps = Deps {
        config: support::config(Info { animations: Some(false), ..info }),
        route: Route::Session { id: opencode_api::generated::SessionID(ID.into()) },
        roots: support::roots(support::paths(home.path()), "test"),
        ..support::deps(Arc::new(fake))
    };
    (support::mount(width, height, deps), home, log)
}

fn rich() -> Info {
    support::decode(r#"{ "experimental": { "rich_media": true }, "session": { "verbosity": "high" } }"#)
}

/// `<leader>i` with no media loaded opens on the newest page with some and adds older pages around the current item,
/// whose picture still shows when it lands after they moved it. An unloaded image holds a hash rather than its bytes,
/// and its message is read once.
#[test]
fn the_viewer_adds_unloaded_pages_without_their_bytes() {
    let picture = |id: &str, name: &str, data: &str| {
        let mut prompt = user(id, 1000, name);
        prompt["files"] = json!([{ "data": data, "mime": "image/png", "name": name, "source": { "type": "inline" } }]);
        prompt
    };
    let old = picture("msg_1", "old.png", &fixture("image.png"));
    let new = picture(
        "msg_2",
        "new.png",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==",
    );
    // The newest image's message is read only once the older page has moved it.
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    let (h, _home, log) = mount(100, 40, rich(), move |seen| match (seen.path.rsplit('/').next(), &seen.query) {
        (Some("message"), query) if query.contains("cursor=c2") => Some(json!({ "data": [old], "cursor": {} })),
        (Some("message"), query) if query.contains("cursor=c1") => {
            Some(json!({ "data": [new], "cursor": { "next": "c2" } }))
        }
        (Some("message"), _) => Some(json!({ "data": [user("msg_3", 1000, "Hi")], "cursor": { "next": "c1" } })),
        (Some("msg_1"), _) => Some(json!({ "data": old })),
        (Some("msg_2"), _) => gate.lock().unwrap().recv().ok().map(|()| json!({ "data": new })),
        _ => None,
    });
    h.wait_for("Hi");
    h.dispatch("session.media.view");
    h.wait_for("2 of 2");
    release.send(()).unwrap();
    h.app.press("i");
    h.wait_for("1×1");
    let gallery = opencode_tui::media::gallery(&h.tui, &opencode_api::generated::SessionID(ID.into()));
    assert!(gallery.iter().all(|item| item.uri.starts_with("lazy:ses_media:")), "{gallery:?}");
    h.app.press("left");
    h.wait_for("1 of 2");
    let reads = |id: &str| log.lock().unwrap().iter().filter(|seen| seen.path.ends_with(id)).count();
    assert!(h.app.wait_until(support::WAIT, || reads("/msg_1") == 1 && reads("/msg_2") == 1));
}

#[test]
fn media_keymap_existence_matches_gallery_across_staged_revert() {
    let mut newest = user("msg_3", 3000, "newest image prompt");
    let file = json!({
        "data": fixture("image.png"), "mime": "image/png", "name": "image.png",
        "source": {"type":"inline"}, "mention":{"text":"@image","start":0,"end":6}
    });
    newest["files"] = json!([file, file]);
    let mut oldest = user("msg_1", 1000, "oldest text prompt");
    oldest["files"] = json!([{
        "data":"QUJD", "mime":"text/plain", "name":"not-media.png", "source":{"type":"inline"}
    }]);
    let info = support::decode(r#"{"experimental":{"rich_media":true}, "session":{"image_preview":false}}"#);
    let (h, _home, _) = mount(100, 40, info, move |seen| {
        seen.path.ends_with("/message").then(|| json!({
            "data":[newest, user("msg_2", 2000, "revert boundary"), oldest],
            "cursor":{}
        }))
    });
    h.wait_for("newest image prompt");
    let session = opencode_api::generated::SessionID(ID.into());
    let has_media = || opencode_tui::media::has_media(&h.tui, &session);
    let gallery = || opencode_tui::media::gallery(&h.tui, &session);
    assert!(has_media());
    assert_eq!(gallery().len(), 1);

    h.tui.data.apply(vec![support::event(ID, "session.revert.staged", 1, json!({
        "sessionID": ID, "revert":{"messageID":"msg_2"}
    }))]);
    assert!(h.app.wait_until(support::WAIT, || !has_media()));
    assert!(gallery().is_empty());

    h.tui.data.apply(vec![support::event(ID, "session.revert.cleared", 2, json!({"sessionID": ID}))]);
    assert!(h.app.wait_until(support::WAIT, has_media));
    assert_eq!(gallery().len(), 1);
}

/// Two continuing pages have no media, then an older image appears. The
/// following viewer keeps its current image and still finishes scanning.
#[test]
fn media_viewer_keeps_selection_through_media_free_pages() {
    let picture = |id: &str, created: u64, name: &str, data: &str| {
        let mut prompt = user(id, created, name);
        prompt["files"] = json!([{ "data": data, "mime": "image/png", "name": name, "source": { "type": "inline" } }]);
        prompt
    };
    let newest = picture("msg_4", 4000, "newest-photo.png", &fixture("image.png"));
    let oldest = picture(
        "msg_1",
        1000,
        "oldest-photo.png",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==",
    );
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    let (h, _home, log) = mount(100, 40, rich(), move |seen| match (seen.path.rsplit('/').next(), &seen.query) {
        (Some("message"), query) if query.contains("cursor=c3") => {
            gate.lock().unwrap().recv_timeout(support::WAIT).ok().map(|()| json!({ "data": [oldest], "cursor": {} }))
        }
        (Some("message"), query) if query.contains("cursor=c2") => {
            Some(json!({ "data": [user("msg_2", 2000, "plain older")], "cursor": { "next": "c3" } }))
        }
        (Some("message"), query) if query.contains("cursor=c1") => {
            Some(json!({ "data": [user("msg_3", 3000, "plain newer")], "cursor": { "next": "c2" } }))
        }
        (Some("message"), _) => Some(json!({ "data": [newest], "cursor": { "next": "c1" } })),
        (Some("msg_1"), _) => Some(json!({ "data": oldest })),
        _ => None,
    });
    h.wait_for("newest-photo.png");
    h.dispatch("session.media.view");
    h.wait_for("1 of 1…");
    let seen_page = |cursor: &str| log.lock().unwrap().iter().any(|seen| seen.query.contains(cursor));
    assert!(h.app.wait_until(support::WAIT, || seen_page("cursor=c3")));
    h.wait_for("1 of 1…");
    release.send(()).unwrap();
    h.wait_for("2 of 2");
    let gallery = opencode_tui::media::gallery(&h.tui, &opencode_api::generated::SessionID(ID.into()));
    assert_eq!(gallery.iter().map(|item| item.name.as_deref()).collect::<Vec<_>>(), [Some("oldest-photo.png"), Some("newest-photo.png")]);
    h.app.press("left");
    h.wait_for("1 of 2");
}

/// `<leader>i` stays on while pages no scan has read may hold media, and goes off once one finds none, as for a whole
/// session without.
#[test]
fn media_view_waits_for_unloaded_pages() {
    for more in [false, true] {
        let (h, _home, _) = mount(100, 40, rich(), move |seen| {
            let (older, next) = (seen.query.contains("cursor="), more.then_some("older"));
            let data = if older { json!([]) } else { json!([user("msg_1", 1000, "Hi")]) };
            seen.path
                .ends_with("/message")
                .then(|| json!({ "data": data, "cursor": { "next": next.filter(|_| !older) } }))
        });
        h.wait_for("Hi");
        let has_media = || opencode_tui::media::has_media(&h.tui, &opencode_api::generated::SessionID(ID.into()));
        assert_eq!(has_media(), more);
        if more {
            h.dispatch("session.media.view");
            h.wait_for("No media in this session");
            assert!(!has_media());
        }
    }
}
