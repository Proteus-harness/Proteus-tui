//! Assistant text and streaming Markdown.

use opencode_api::generated::{AbsolutePath, LocationRef, SessionMessageAssistant, SessionMessageAssistantText};
use opentui::widget::Markdown;

use super::super::find::FindPartId;
use super::super::find_view::{FindMarkdown, feed_prefixed, raw_prefix};
use super::images::Images;
use super::list::{Context, RowEvent};
use crate::features::session_links::{self, Links};
use crate::prelude::*;

/// Assistant text: Markdown in a box padded 3 from the left, streaming until the message
/// completes.
pub struct TextPart {
    root: View,
    markdown: Markdown,
    _links: Rc<Links>,
    /// Hook-free until the text first may hold inline math or a session ID.
    find: FindMarkdown,
    /// This widget's raw document was examined by `show`, not set by Find.
    inline_checked: Cell<bool>,
    streaming: Cell<bool>,
    /// The videos the text names, under it, while the transcript shows media.
    images: Images,
    /// The files whose existence this part asked about.
    asked: RefCell<std::collections::HashSet<String>>,
    /// Renders the part's row again once a check finds a file it names.
    found: Rc<dyn Fn(&Tui)>,
    key: Rc<Cell<Option<opencode_store::MessageKey>>>,
}

/// Look behind the verified prefix by up to one marker minus one byte: `ses_` is longest.
fn inline_probe(text: &str, checked: usize) -> &str {
    &text[text.floor_char_boundary(checked.saturating_sub("ses_".len() - 1))..]
}

impl TextPart {
    pub fn new(cx: &Context<'_>) -> Self {
        let markdown =
            opencode_ui::markdown::view_without_hook(cx.app, cx.theme, cx.syntax, cx.renderers, cx.conceal, true);
        let links = session_links::clicks(cx.tui, &markdown);
        let body = View::new(cx.app).padding_edge(Edge::Left, 3).shrink(0.0).child(&markdown);
        let images = Images::new(cx, 3);
        let root = View::new(cx.app).column().shrink(0.0).child(&body).child(images.root());
        let (key, events) = (Rc::new(Cell::new(None)), cx.events.clone());
        let row = key.clone();
        let found: Rc<dyn Fn(&Tui)> = Rc::new(move |_: &Tui| {
            if let Some(key) = row.get() {
                events.send(RowEvent::Switched(key));
            }
        });
        Self {
            root,
            markdown,
            _links: links,
            find: FindMarkdown::hook_free(),
            inline_checked: Cell::new(false),
            streaming: Cell::new(true),
            images,
            asked: RefCell::default(),
            found,
            key,
        }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        let colors = opencode_ui::markdown::view_colors(cx.theme, cx.syntax);
        let width = self.markdown.rect().width as u16;
        opencode_plugin::claim::with_fence_width(width, || {
            opencode_ui::markdown::restyle(&self.markdown, cx.theme, colors, cx.syntax);
        });
    }

    pub fn update(
        &self,
        cx: &Context<'_>,
        message: &SessionMessageAssistant,
        ordinal: usize,
        part: &SessionMessageAssistantText,
    ) {
        // A fence a plugin claims gets the Markdown's width before the Markdown is laid out.
        let laid = self.markdown.rect().width as u16;
        let width = if laid > 0 { laid } else { cx.content.saturating_sub(3) };
        opencode_plugin::claim::with_fence_width(width, || self.show(cx, message, ordinal, part));
    }

    pub fn update_find(
        &self,
        cx: &Context<'_>,
        message: &SessionMessageAssistant,
        ordinal: usize,
        part: &SessionMessageAssistantText,
    ) {
        self.inline_checked.set(false);
        let text = part.text.trim();
        if text.is_empty() {
            return;
        }
        self.find.sync(cx, &self.markdown, &self._links, &message.id.0, FindPartId::Text(ordinal), text);
    }

    fn show(
        &self,
        cx: &Context<'_>,
        message: &SessionMessageAssistant,
        ordinal: usize,
        part: &SessionMessageAssistantText,
    ) {
        let text = part.text.trim();
        self.root.visible(!text.is_empty());
        let find_active = cx.find.is_some();
        let prefix = if find_active { None } else { raw_prefix(&self.markdown, text) };
        if self.find.is_hook_free() {
            // The renderer set does not change during the lifetime of this transcript. If the
            // checked document is a prefix, only a new suffix (including split markers) can need a hook.
            let checked = if !find_active && self.inline_checked.get() { prefix.unwrap_or(0) } else { 0 };
            let probe = inline_probe(text, checked);
            if opencode_ui::markdown::may_hold_math(probe, cx.renderers) || probe.contains("ses_") {
                self._links.hook(cx.tui, cx.renderers);
                self.find.hooked();
            }
        }
        self.inline_checked.set(!find_active);
        self.markdown.conceal(cx.conceal);
        let streaming = message.time.completed.is_none();
        if find_active && !text.is_empty() && self.markdown.with_markdown(str::is_empty) {
            if self.streaming.replace(streaming) != streaming {
                self.markdown.streaming(streaming);
            }
            self.find.sync(cx, &self.markdown, &self._links, &message.id.0, FindPartId::Text(ordinal), text);
            return;
        }
        // Content goes in before streaming ends, so completion keeps the final tokens.
        if find_active {
            self.find.feed(&self.markdown, text, true);
        } else {
            feed_prefixed(&self.markdown, text, prefix);
        }
        if self.streaming.replace(streaming) != streaming {
            self.markdown.streaming(streaming);
        }
        if !text.is_empty() {
            self.find.sync(cx, &self.markdown, &self._links, &message.id.0, FindPartId::Text(ordinal), text);
        }
        self.show_media(cx, message, ordinal);
    }

    /// The existing videos this text names, once the reply has finished (`SessionMedia` under `TextPart`).
    fn show_media(&self, cx: &Context<'_>, message: &SessionMessageAssistant, ordinal: usize) {
        self.key.set(cx.lookup.key(&message.id.0));
        if !cx.rich_media {
            self.images.hide();
            return;
        }
        self.images.update_media(cx, || {
            let Some(directory) = cx.directory.filter(|_| message.time.completed.is_some()) else { return Vec::new() };
            let location = LocationRef { directory: AbsolutePath(directory.to_owned()), workspace_id: None };
            let exists = |file: &str, location: &LocationRef| {
                crate::media::checks::exists(cx.tui, file, location, &self.asked, &self.found)
            };
            crate::media::model::reply_media_for_part(
                message,
                &location,
                &crate::media::mentioned(cx.tui, &exists),
                ordinal,
            )
        });
    }
}
