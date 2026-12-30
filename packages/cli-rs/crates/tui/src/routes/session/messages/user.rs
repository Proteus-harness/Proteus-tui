//! User prompts, attachments, and mention chips.

use std::sync::LazyLock;

use opencode_api::generated::{
    PromptBase64, PromptFileAttachment, PromptFileSource, SessionInboxDelivery, SessionMessageID, SessionMessageUser,
    SkillName,
};
use opencode_ui::theme::ThemeMode;
use regex::Regex;

use super::super::find::{FindMatch, FindPartKey, find_ranges, paint_dense_user_find, paint_spans, wrapped_row};
use super::images::Images;
use super::list::Context;

use crate::prelude::*;

#[derive(PartialEq)]
struct UserFind {
    pattern_key: String,
    current: Option<usize>,
    colors: (Color, Color, Color),
}

pub struct User {
    root: View,
    text: Text,
    skills: View,
    files: View,
    images: Images,
    image_options: Cell<Option<(bool, bool)>>,
    color: Cell<Option<Color>>,
    rendered: RefCell<Option<Shown>>,
    find_applied: Cell<bool>,
    find_state: RefCell<Option<Box<UserFind>>>,
    hover: Rc<Cell<bool>>,
    id: Rc<RefCell<String>>,
    /// The box its hover handler restyles. The handler holds it weakly: a widget whose handler holds the widget
    /// is never freed.
    _body: Rc<View>,
}

impl User {
    pub fn new(cx: &Context<'_>) -> Self {
        let theme = cx.theme;
        let raised = theme.background.raised.base;
        let text = Text::new(cx.app, "").fg(theme.text.base).wrap(WrapMode::Word);
        let chips = || View::new(cx.app).row().flex_wrap(Wrap::Wrap).gap(1).padding_edge(Edge::Top, 1).visible(false);
        let (skills, files) = (chips(), chips());
        let body = View::new(cx.app)
            .column()
            .padding_edge(Edge::Top, 1)
            .padding_edge(Edge::Bottom, 1)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            .bg(raised)
            .shrink(0.0)
            .child(&text)
            .child(&skills)
            .child(&files);
        let body = Rc::new(body);
        let (live, hover) = (cx.tui.live_theme(), Rc::new(Cell::new(false)));
        let hovering = hover.clone();
        body.on_hover(bind!(body, |body, _, hovered| {
            hovering.set(hovered);
            paint_body(&body, &live.get(), hovered);
        }));
        // A release ending a selection must not open message actions.
        let id = Rc::new(RefCell::new(String::new()));
        let (weak, session, clicked) = (cx.tui.weak(), cx.session.clone(), id.clone());
        body.mouse_pointer(MousePointer::POINTER).on_mouse(move |_, event| {
            if event.kind != MouseEventKind::Up(MouseButton::Left) {
                return;
            }
            let Some(tui) = weak.upgrade() else { return };
            if tui.app.selected_text().is_some_and(|text| !text.is_empty()) {
                return;
            }
            // The app opens the clicked link.
            if crate::features::links::link_at(&tui.app, event.x, event.y).is_some() {
                return;
            }
            let message = clicked.borrow().clone();
            let delivery = tui.data.read(|state| crate::routes::session::queued::delivery(state, &session, &message));
            if delivery == Some(SessionInboxDelivery::Steer) {
                crate::dialogs::pending_steer::show(&tui, session.clone(), message);
                return;
            }
            crate::dialogs::message::show(&tui, session.clone(), message);
        });
        let images = Images::new(cx, 2);
        let root = View::new(cx.app)
            .column()
            .border(BorderStyle::Heavy)
            .border_sides(Sides::LEFT)
            .bg(raised)
            .child(images.root())
            .child(&*body);
        Self {
            root,
            text,
            skills,
            files,
            images,
            image_options: Cell::new(None),
            color: Cell::new(None),
            rendered: RefCell::default(),
            find_applied: Cell::new(false),
            find_state: RefCell::default(),
            hover,
            id,
            _body: body,
        }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        let raised = cx.theme.background.raised.base;
        self.text.fg(cx.theme.text.base);
        self.root.bg(raised);
        paint_body(&self._body, cx.theme, self.hover.get());
        self.color.set(None);
        self.rendered.take();
        self.find_state.take();
        self.images.restyle(cx.theme);
    }

    pub fn update(&self, cx: &Context<'_>, message: &SessionMessageUser) {
        message.id.0.clone_into(&mut self.id.borrow_mut());
        let pending = crate::routes::session::queued::delivery(cx.state, cx.session, &message.id.0);
        let color = match pending {
            Some(_) => cx.theme.border.base,
            None => cx.agent_color(cx.session_agent.unwrap_or("build")),
        };
        if self.color.replace(Some(color)) != Some(color) {
            self.root.border_color(color);
        }
        let shown = match self.rendered.borrow().as_ref() {
            Some(shown) => shown.refresh(message, cx.image_preview),
            None => Some(Shown::of(message, cx.image_preview)),
        };
        let files = message.files.as_deref().unwrap_or_default();
        let same_media_inputs = cx.image_preview && cx.rich_media
            && self.rendered.borrow().as_ref().is_some_and(|old| {
                shown.as_ref().is_none_or(|next| old.same_media_inputs(next))
            });
        self.update_images(cx, message, files, shown.is_some(), same_media_inputs);
        let Some(shown) = shown else {
            self.update_find(cx, message);
            return;
        };
        let skills = message.skills.as_deref().unwrap_or_default();
        self.root.visible(!message.text.trim().is_empty() || !files.is_empty() || !skills.is_empty());
        self.find_state.take();
        if cx.find.is_some() {
            self.paint_find(cx, message, Some(&shown.text));
        } else {
            self.find_applied.set(false);
            self.text.set_text(linked(&message.text, cx.theme.markdown.link));
        }

        self.skills.clear();
        self.skills.visible(!skills.is_empty());
        for skill in skills {
            self.skills.add(&chip(cx, "skill", skill.name.as_str()));
        }
        self.files.clear();
        self.files.visible(!files.is_empty());
        for file in files {
            let label = if file.mime == "application/x-directory" { "dir" } else { "file" };
            let name = match (&file.name, &file.source) {
                (Some(name), _) => name.as_str(),
                (None, PromptFileSource::Uri(source)) => source.uri.as_str(),
                (None, _) => "attachment",
            };
            self.files.add(&chip(cx, label, name));
        }
        *self.rendered.borrow_mut() = Some(shown);
    }

    fn update_images(
        &self,
        cx: &Context<'_>,
        message: &SessionMessageUser,
        files: &[PromptFileAttachment],
        changed: bool,
        same_media_inputs: bool,
    ) {
        let options = Some((cx.rich_media, cx.image_preview));
        if self.image_options.replace(options) == options && !changed {
            return;
        }
        if cx.rich_media {
            self.images.update_user_media(cx, message, same_media_inputs);
        } else {
            self.images.update_user(cx, files);
        }
    }

    pub fn update_find(&self, cx: &Context<'_>, message: &SessionMessageUser) {
        if cx.find.is_none() && !self.find_applied.get() {
            return;
        }
        self.paint_find(cx, message, None);
    }

    fn paint_find(&self, cx: &Context<'_>, message: &SessionMessageUser, mounted_text: Option<&Rc<String>>) {
        let Some(active) = cx.find else {
            if self.find_applied.replace(false) {
                self.find_state.take();
                self.text.set_text(linked(&message.text, cx.theme.markdown.link));
            }
            return;
        };
        let key = FindPartKey::message(&message.id.0);
        let current = active.current_occurrence(&key);
        let colors = (cx.theme.find.text.current, cx.theme.find.background.r#match, cx.theme.find.background.current);
        let next = UserFind { pattern_key: active.pattern.key.clone(), current, colors };
        if self.find_applied.get() && self.find_state.borrow().as_deref() == Some(&next) {
            return;
        }
        let (spans, offset) = if message.text.len() >= 64 * 1024
            && let Some(painted) = paint_dense_user_find(&message.text, &active.pattern, current, cx.theme)
        {
            painted
        } else {
            let ranges = find_ranges(&message.text, Some(&active.pattern));
            let spans = paint_spans(linked(&message.text, cx.theme.markdown.link), &ranges, 0, current, cx.theme);
            let offset = current.and_then(|index| ranges.get(index)).map(|range| range.start);
            (spans, offset)
        };
        self.text.set_text(spans);
        self.find_applied.set(true);
        *self.find_state.borrow_mut() = Some(Box::new(next));
        if let Some(occurrence) = current
            && let Some(offset) = offset
        {
            let widget = self.text.downgrade();
            // Rewrapping needs the complete matching line, not any later lines.
            let end = message.text[offset..].find('\n').map_or(message.text.len(), |next| offset + next);
            let needed = &message.text[..end];
            // The painted row already keeps these bytes. The delayed locator
            // borrows that snapshot, without pinning the prompt after unmount.
            let mounted = mounted_text.map(Rc::downgrade).or_else(|| {
                self.rendered
                    .borrow()
                    .as_ref()
                    .filter(|shown| shown.id == message.id && shown.text.get(..end) == Some(needed))
                    .map(|shown| Rc::downgrade(&shown.text))
            });
            // A Find-only update can see a new message before normal row
            // projection catches up. Keep the exact old prefix path for it.
            let prefix = mounted.is_none().then(|| needed.to_owned());
            active.located(FindMatch { key, occurrence }, move || {
                let widget = widget.upgrade()?;
                let rect = widget.rect();
                let shared = mounted.as_ref().and_then(Weak::upgrade);
                let text = shared.as_deref().and_then(|text| text.get(..end)).or(prefix.as_deref())?;
                (rect.height > 0.0).then(|| rect.screen_y + f64::from(wrapped_row(text, offset, rect.width as u16)))
            });
        }
    }
}

/// Paint inputs only. Hidden message metadata and skill bodies stay in the store, and attachment bytes are
/// represented by their existing fingerprints when image previews are enabled.
struct Shown {
    id: SessionMessageID,
    text: Rc<String>,
    files: Option<Vec<PromptFileAttachment>>,
    skills: Vec<SkillName>,
    hashes: Vec<u64>,
}

impl Shown {
    fn refresh(&self, message: &SessionMessageUser, image_preview: bool) -> Option<Self> {
        if !self.same_descriptors(message) {
            return Some(Self::with_hashes(message, Self::visible_hashes(message, image_preview), Some(&self.text)));
        }
        // Hidden media bytes do not affect any painted part. Do not hash the entire inline
        // payload on mount or refresh; enabling previews checks the bytes before showing them.
        if !image_preview {
            return None;
        }
        let mut fresh = Self::hashes(message);
        if self.hashes.len() != fresh.len() {
            return Some(Self::with_hashes(message, fresh.collect(), Some(&self.text)));
        }
        for (index, (&saved, next)) in self.hashes.iter().zip(fresh.by_ref()).enumerate() {
            if saved != next {
                let hashes = self.hashes[..index].iter().copied().chain(std::iter::once(next)).chain(fresh).collect();
                return Some(Self::with_hashes(message, hashes, Some(&self.text)));
            }
        }
        None
    }

    // The refresh already computed the attachment hashes. Use them only
    // to avoid comparing known-different payloads; the strip still checks
    // exact URI bytes before sharing an allocation.
    fn same_media_inputs(&self, next: &Self) -> bool {
        self.hashes == next.hashes
            && self.files.iter().flatten().map(|file| &file.mime).eq(next.files.iter().flatten().map(|file| &file.mime))
    }

    fn same_descriptors(&self, message: &SessionMessageUser) -> bool {
        if self.id != message.id
            || self.text.as_str() != message.text
            || !self.skills.iter().eq(Self::skill_names(message))
        {
            return false;
        }
        match (&self.files, &message.files) {
            (None, None) => true,
            (Some(old), Some(new)) if old.len() == new.len() => old.iter().zip(new).all(|(old, new)| {
                let PromptFileAttachment { data: _, mime, source, name, description, mention } = new;
                &old.mime == mime
                    && &old.source == source
                    && &old.name == name
                    && &old.description == description
                    && &old.mention == mention
            }),
            _ => false,
        }
    }

    fn skill_names(message: &SessionMessageUser) -> impl Iterator<Item = &SkillName> {
        message.skills.iter().flatten().map(|skill| &skill.name)
    }

    fn hashes(message: &SessionMessageUser) -> impl ExactSizeIterator<Item = u64> + '_ {
        message.files.as_deref().unwrap_or_default().iter().map(|file| attachment_hash(&file.data))
    }

    fn visible_hashes(message: &SessionMessageUser, image_preview: bool) -> Vec<u64> {
        if image_preview { Self::hashes(message).collect() } else { Vec::new() }
    }

    fn of(message: &SessionMessageUser, image_preview: bool) -> Self {
        Self::with_hashes(message, Self::visible_hashes(message, image_preview), None)
    }

    fn with_hashes(message: &SessionMessageUser, hashes: Vec<u64>, previous: Option<&Rc<String>>) -> Self {
        let files = message.files.as_ref().map(|files| {
            files
                .iter()
                .map(|PromptFileAttachment { data: _, mime, source, name, description, mention }| {
                    PromptFileAttachment {
                        data: PromptBase64::default(),
                        mime: mime.clone(),
                        source: source.clone(),
                        name: name.clone(),
                        description: description.clone(),
                        mention: mention.clone(),
                    }
                })
                .collect()
        });
        Self {
            id: message.id.clone(),
            text: previous
                .filter(|text| text.as_str() == message.text)
                .map(Rc::clone)
                .unwrap_or_else(|| Rc::new(message.text.clone())),
            files,
            skills: Self::skill_names(message).cloned().collect(),
            hashes,
        }
    }
}

fn attachment_hash(data: &PromptBase64) -> u64 {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    BuildHasherDefault::<DefaultHasher>::default().hash_one(&data.0)
}

/// The prompt as written, with its http(s) URLs as links, split like the web app's linked text.
/// Keep slices borrowed through the highlight pass; the text widget takes ownership when installing them.
fn linked(text: &str, link: Color) -> Vec<Span<'_>> {
    if text.is_empty() {
        return Vec::new();
    }
    // Start at the first possible scheme, without compiling the regex for
    // plain text. Bound the work when a prompt repeatedly mentions "http".
    static HTTP: LazyLock<memchr::memmem::Finder<'static>> = LazyLock::new(|| memchr::memmem::Finder::new(b"http"));
    let bytes = text.as_bytes();
    let possible = HTTP.find_iter(bytes).enumerate().find_map(|(checked, start)| {
        let suffix = &bytes[start + 4..];
        (checked == 4 || suffix.starts_with(b"://") || suffix.starts_with(b"s://")).then_some(start)
    });
    let Some(search_from) = possible else { return vec![Span::raw(text)] };
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"'`]+"#).expect("valid regex"));
    let mut spans = Vec::new();
    let mut last = 0;
    for found in URL.find_iter(&text[search_from..]) {
        // Sentence punctuation and closing brackets after a URL are almost never part of it.
        let href = found.as_str().trim_end_matches([')', ',', '.', ';', ':', '!', '?', ']']);
        if opencode_api::js::parse_url(href).is_err() {
            continue;
        }
        let start = search_from + found.start();
        if start > last {
            spans.push(Span::raw(&text[last..start]));
        }
        spans.push(Span::styled(href, Style::new().fg(link).underline()).link(href));
        last = start + href.len();
    }
    if last < text.len() {
        spans.push(Span::raw(&text[last..]));
    }
    spans
}

fn paint_body(body: &View, theme: &Theme, hover: bool) {
    let raised = &theme.background.raised.base;
    body.bg(if hover { theme.decrease(raised, 1) } else { *raised });
}

fn chip(cx: &Context<'_>, label: &str, name: &str) -> Text {
    let theme = cx.theme;
    let accent = theme.accent().step(if cx.mode == ThemeMode::Light { 300 } else { 200 });
    Text::new(
        cx.app,
        vec![
            Span::styled(format!(" {label} "), Style::new().bg(accent).fg(theme.background.raised.base).bold()),
            Span::styled(
                format!(" {name} "),
                Style::new().bg(theme.decrease(&theme.background.raised.base, 1)).fg(theme.text.muted),
            ),
        ],
    )
    .fg(theme.text.base)
}

#[cfg(test)]
mod linked_tests {
    use super::*;

    #[test]
    fn media_inputs_gate_allows_metadata_changes_but_rejects_new_bytes_or_mime() {
        let file = PromptFileAttachment {
            data: PromptBase64("QQ==".repeat(128)),
            mime: "image/png".into(),
            source: PromptFileSource::Inline(Default::default()),
            name: Some("old".into()),
            description: None,
            mention: None,
        };
        let old = SessionMessageUser {
            text: "old".into(),
            files: Some(vec![file.clone()]),
            ..Default::default()
        };
        let prev = Shown::of(&old, true);
        let mut next = old.clone();
        next.text = "new".into();
        next.files.as_mut().unwrap()[0].name = Some("new".into());
        assert!(prev.same_media_inputs(&prev.refresh(&next, true).unwrap()));
        next.files.as_mut().unwrap()[0].data.0.push('x');
        assert!(!prev.same_media_inputs(&prev.refresh(&next, true).unwrap()));
        next.files.as_mut().unwrap()[0].data = file.data;
        next.files.as_mut().unwrap()[0].mime = "image/jpeg".into();
        assert!(!prev.same_media_inputs(&prev.refresh(&next, true).unwrap()));
        next.files = None;
        assert!(!prev.same_media_inputs(&prev.refresh(&next, true).unwrap()));
    }

    #[test]
    fn plain_prompts_and_prefixed_http_links_keep_borrowed_exact_spans() {
        let color = Color::rgb(10, 100, 220);
        assert!(linked("", color).is_empty());
        for text in
            ["normal prompt without links", "🧭 file://local/report", "HTTPS://example.com", "check http then continue"]
        {
            assert_eq!(linked(text, color), [Span::raw(text)]);
        }
        for prefix in [
            "🧭 Note (",
            "中 file://local then (",
            "🧭httpx:// text (",
            "Быстрая проверка (",
            "an http word first (",
            "http http http http http http (",
        ] {
            let url = "https://example.com/path?q=1";
            let text = format!("{prefix}{url}), summary");
            let styled = Span::styled(url, Style::new().fg(color).underline()).link(url);
            assert_eq!(linked(&text, color), [Span::raw(prefix), styled, Span::raw("), summary")]);
        }
    }
}

#[cfg(test)]
mod shown_tests {
    use super::*;
    use opencode_api::generated::{PromptFileSourceInline, tag};

    #[test]
    fn hidden_attachments_skip_hashes_but_enabling_checks_current_bytes() {
        let file = |data: &str| PromptFileAttachment {
            data: PromptBase64(data.repeat(1 << 18)),
            mime: "image/png".into(),
            source: PromptFileSource::Inline(PromptFileSourceInline { r#type: tag::Inline }),
            name: Some("picture.png".into()),
            description: None,
            mention: None,
        };
        let mut message = SessionMessageUser {
            id: SessionMessageID("msg_1".into()),
            text: "Describe the picture".into(),
            files: Some(vec![file("A"), file("B")]),
            ..Default::default()
        };
        let hidden = Shown::of(&message, false);
        assert!(hidden.hashes.is_empty());
        assert!(hidden.same_descriptors(&message));
        assert!(hidden.refresh(&message, false).is_none());
        message.files.as_mut().unwrap()[1].data = file("C").data;
        assert!(hidden.refresh(&message, false).is_none());
        let shown = hidden.refresh(&message, true).unwrap();
        assert_eq!(shown.hashes, Shown::hashes(&message).collect::<Vec<_>>());
        assert!(!hidden.same_media_inputs(&shown));
        assert!(Rc::ptr_eq(&shown.text, &hidden.text));
        assert!(shown.refresh(&message, true).is_none());

        // A whole preview generation may pass with different bytes while hidden, even if
        // the last visible row's fingerprint still has the same number of attachments.
        message.files.as_mut().unwrap()[0].data = file("D").data;
        assert!(shown.refresh(&message, false).is_none());
        let changed = shown.refresh(&message, true).unwrap();
        assert_eq!(changed.hashes, Shown::hashes(&message).collect::<Vec<_>>());
        assert!(!shown.same_media_inputs(&changed));

        message.files.as_mut().unwrap()[0].name = Some("another.png".into());
        let descriptor = changed.refresh(&message, false).unwrap();
        assert!(descriptor.hashes.is_empty());
        assert!(descriptor.same_descriptors(&message));
        let bytes = &message.files.as_ref().unwrap()[0].data.0;
        assert_eq!(bytes.len(), 1 << 18);
        assert!(bytes.bytes().all(|byte| byte == b'D'));
        let visible = descriptor.refresh(&message, true).unwrap();
        assert_eq!(visible.hashes, changed.hashes);

        message.files = None;
        let empty = visible.refresh(&message, false).unwrap();
        assert!(empty.hashes.is_empty());
        assert!(empty.refresh(&message, true).is_none());
    }
}
