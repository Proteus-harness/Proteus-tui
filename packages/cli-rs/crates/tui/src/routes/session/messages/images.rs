//! Image previews for user messages and tool results. Inline data decodes locally; media references fetch by hash.

use bytes::Bytes;
use opencode_api::generated::{
    ExperimentalMediaGetInput, MediaHash, PromptFileAttachment, SessionMessageAssistantTool,
    SessionMessageAssistantToolState, SessionMessageUser, ToolContent,
};
use opencode_store::Data;
use opencode_ui::prompt_input::attach::data_uri;

use super::list::Context;

use crate::media::model::{
    AttachmentDisplay, attachment_uri, matches_attachment_uri, media_hash, tool_media_reusing, user_media,
    user_media_reusing,
};
use crate::media::preview::{self, Gallery};
use crate::prelude::*;

pub struct Images {
    /// The rich-media strip only while it is shown. Most transcript rows have no media.
    strip: RefCell<Option<Rc<crate::media::tile::Strip>>>,
    padding_left: u16,
    app: App,
    data: Data,
    tui: std::rc::Weak<crate::app::Tui>,
    root: View,
    /// The images shown, and the height of their cells.
    rendered: RefCell<Option<(Gallery, u16)>>,
    inline: RefCell<Option<Rc<Inline>>>,
}

/// The inline strip's own cache and fallback labels. Hidden or replaced strips drop their caches, and
/// an old pending thumbnail read cannot populate a new strip.
#[derive(Default)]
struct Inline {
    media: RefCell<HashMap<String, Bytes>>,
    texts: RefCell<Vec<Text>>,
}

impl Images {
    pub fn new(cx: &Context<'_>, padding_left: u16) -> Self {
        let root = View::new(cx.app)
            .row()
            .shrink(0.0)
            .gap(1)
            .padding_edge(Edge::Top, 1)
            .padding_edge(Edge::Left, padding_left)
            .padding_edge(Edge::Right, 2)
            .padding_edge(Edge::Bottom, 1)
            .visible(false);
        Self {
            strip: RefCell::default(),
            padding_left,
            app: cx.app.clone(),
            data: cx.tui.data.clone(),
            tui: cx.tui.weak(),
            root,
            rendered: RefCell::default(),
            inline: RefCell::default(),
        }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, theme: &Theme) {
        if let Some(strip) = self.strip.borrow().as_ref() {
            strip.restyle(theme);
        }
        if let Some(inline) = self.inline.borrow().as_ref() {
            for text in inline.texts.borrow().iter() {
                text.fg(theme.text.base);
            }
        }
    }

    /// `SessionMedia`: the session's media `items` in tiles. A tile opens the viewer over the whole session's gallery
    /// at that item, while the transcript shows media.
    pub fn update_media(&self, cx: &Context<'_>, build: impl FnOnce() -> Vec<crate::media::model::MediaItem>) {
        if !cx.image_preview {
            self.hide();
            return;
        }
        let items = build();
        if items.is_empty() {
            self.hide();
            return;
        }
        let existing = self.strip.borrow().clone();
        let strip = existing.unwrap_or_else(|| {
            self.clear_inline();
            let strip = Rc::new(crate::media::tile::Strip::new(cx.tui));
            self.root.add(strip.root());
            self.strip.replace(Some(strip.clone()));
            strip
        });
        let items = Rc::new(items);
        self.root.visible(true);
        let height = preview::height(cx.app);
        // The left border of a user message takes one more cell.
        let width = cx.content.saturating_sub(self.padding_left + 3);
        let (session, shown) = (cx.session.clone(), items.clone());
        strip.update(
            items,
            width,
            height,
            Rc::new(move |tui, index| crate::media::open_gallery(tui, &session, shown.get(index))),
        );
    }

    pub(super) fn update_user_media(&self, cx: &Context<'_>, message: &SessionMessageUser, same_inputs: bool) {
        self.update_media(cx, || {
            if !same_inputs {
                return user_media(message);
            }
            let strip = self.strip.borrow();
            match strip.as_ref() {
                Some(strip) => strip.with_items(|prior| user_media_reusing(message, prior)),
                None => user_media(message),
            }
        });
    }

    pub(crate) fn update_tool(&self, cx: &Context<'_>, message: &str, tool: &SessionMessageAssistantTool) {
        if cx.rich_media {
            self.update_media(cx, || {
                let strip = self.strip.borrow();
                match strip.as_ref() {
                    Some(strip) => strip.with_items(|prior| tool_media_reusing(message, tool, prior)),
                    None => tool_media_reusing(message, tool, &[]),
                }
            });
            return;
        }
        if !cx.image_preview {
            self.hide();
            return;
        }
        if let Some(height) = self.inline_height(cx, tool_images(tool), |shown, incoming| shown == incoming) {
            self.show_inline(tool_images(tool).map(str::to_owned), height);
        }
    }

    pub(super) fn update_user(&self, cx: &Context<'_>, files: &[PromptFileAttachment]) {
        if !cx.image_preview {
            self.hide();
            return;
        }
        let visible = AttachmentDisplay::Images.files(files).map(|(_, file)| file);
        if let Some(height) = self.inline_height(cx, visible, matches_attachment_uri) {
            self.show_inline(user_images(files).into_iter(), height);
        }
    }

    /// Check the displayed URI bytes before owning new ones for the inline gallery.
    fn inline_height<T>(
        &self,
        cx: &Context<'_>,
        items: impl Iterator<Item = T>,
        matches: impl Fn(&str, T) -> bool,
    ) -> Option<u16> {
        let mut items = items.peekable();
        if items.peek().is_none() {
            self.hide();
            return None;
        }
        self.clear_tiles();
        let height = preview::height(cx.app);
        let same = |(shown, at): &(Gallery, u16)| {
            *at == height
                && shown.iter().all(|(uri, _)| items.next().is_some_and(|item| matches(uri, item)))
                && items.next().is_none()
        };
        (!self.rendered.borrow().as_ref().is_some_and(same)).then_some(height)
    }

    fn show_inline(&self, uris: impl Iterator<Item = String>, height: u16) {
        self.root.clear();
        let inline = self.inline.borrow_mut().get_or_insert_with(Rc::default).clone();
        inline.texts.borrow_mut().clear();
        self.root.visible(true);
        // The row, its click handlers, and an open viewer share the same immutable gallery.
        let images: Gallery = uris.map(|uri| (uri, None)).collect();
        let overflow = preview::row(&self.app, &self.root, &images, height, |cell, uri, index| {
            self.show(cell, uri, &inline);
            let (tui, images) = (self.tui.clone(), images.clone());
            cell.mouse_pointer(MousePointer::POINTER).on_mouse(move |cx, event| {
                if event.kind != MouseEventKind::Up(MouseButton::Left) {
                    return;
                }
                cx.stop_propagation();
                if let Some(tui) = tui.upgrade() {
                    crate::dialogs::image_preview::show_shared(&tui, images.clone(), index);
                }
            });
        });
        if let Some((cell, more)) = overflow {
            self.root.add(&cell.child(&more));
            inline.texts.borrow_mut().push(more);
        }
        *self.rendered.borrow_mut() = Some((images, height));
    }

    pub fn hide(&self) {
        self.clear_tiles();
        self.clear_inline();
        self.root.visible(false);
    }

    fn clear_tiles(&self) {
        if let Some(strip) = self.strip.take() {
            self.root.clear();
            strip.clear();
        }
    }

    fn clear_inline(&self) {
        if self.rendered.take().is_some() {
            self.root.clear();
            self.inline.take();
        }
    }

    /// Puts the image, or `No preview` when it cannot load, into `cell`.
    fn show(&self, cell: &View, uri: &str, inline: &Rc<Inline>) {
        if let Some(hash) = media_hash(uri) {
            if let Some(bytes) = inline.media.borrow().get(uri) {
                place(&self.app, cell, Some(bytes), &inline.texts);
                return;
            }
            let client = self.data.client().clone();
            let input = ExperimentalMediaGetInput { hash: MediaHash(hash.to_owned()) };
            let (cell, inline, uri, app) = (cell.clone(), Rc::downgrade(inline), uri.to_owned(), self.app.clone());
            self.app.spawn(async move { client.experimental_media_get(&input).await }, move |_, result| {
                let Some(inline) = inline.upgrade() else { return };
                // An update can replace the cells while keeping the same inline cache.
                if cell.parent().is_none() {
                    return;
                }
                let bytes = result.ok();
                place(&app, &cell, bytes.as_deref(), &inline.texts);
                if let Some(bytes) = bytes {
                    inline.media.borrow_mut().insert(uri, bytes);
                }
            });
            return;
        }
        place(&self.app, cell, data_uri(uri).as_deref(), &inline.texts);
    }
}

fn place(app: &App, cell: &View, bytes: Option<&[u8]>, texts: &RefCell<Vec<Text>>) {
    cell.clear();
    if let Some(text) = preview::place(app, cell, bytes) {
        texts.borrow_mut().push(text);
    }
}

/// The images of a user message's attachments, each once (`deduplicateVisibleImages`).
pub fn user_images(files: &[PromptFileAttachment]) -> Vec<String> {
    AttachmentDisplay::Images.files(files).map(|(_, file)| attachment_uri(file)).collect()
}

fn tool_images(tool: &SessionMessageAssistantTool) -> impl Iterator<Item = &str> {
    let content = match &tool.state {
        SessionMessageAssistantToolState::Completed(done) => done.content.as_slice(),
        SessionMessageAssistantToolState::Error(failed) => failed.content.as_deref().unwrap_or_default(),
        _ => &[],
    };
    content.iter().filter_map(|item| match item {
        ToolContent::File(file)
            if file.mime.starts_with("image/")
                    // An empty data URI marks a payload discarded while previews are off.
                    && ((file.uri.starts_with("data:image/") && !file.uri.ends_with(','))
                        || media_hash(&file.uri).is_some()) =>
        {
            Some(file.uri.as_str())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_uris_name_their_hash() {
        let hash = "a".repeat(64);
        assert_eq!(media_hash(&format!("media:{hash}")), Some(hash.as_str()));
        assert_eq!(media_hash("media:abc"), None);
    }

    #[test]
    fn image_strips_and_galleries_keep_their_mention_rules_and_indices() {
        use opencode_api::generated::{PromptBase64, PromptFileSource, PromptMention};
        let image = |text: &str| PromptFileAttachment {
            data: PromptBase64("QQ==".into()),
            mime: "image/png".into(),
            source: PromptFileSource::Inline(Default::default()),
            name: None,
            description: None,
            mention: Some(PromptMention { text: text.into(), ..Default::default() }),
        };
        let files = [image(""), image(""), image("@a"), image("@a"), image("@b")];
        let shown: Vec<_> = crate::media::model::visible_files(&files).map(|(index, _)| index).collect();
        assert_eq!(shown, [0, 1, 2, 4]);
        assert_eq!(user_images(&files), ["data:image/png;base64,QQ=="; 3]);
        for file in &files {
            assert!(matches_attachment_uri(&attachment_uri(file), file));
            assert!(!matches_attachment_uri("data:image/png;base64,QA==", file));
        }
        let mut media = image("@m");
        media.data.0 = format!("media:{}", "a".repeat(64));
        assert!(matches_attachment_uri(&media.data.0, &media));
        assert!(!matches_attachment_uri("data:image/png;base64,QQ==", &media));
    }
}
