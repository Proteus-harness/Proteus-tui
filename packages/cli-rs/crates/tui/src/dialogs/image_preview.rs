//! Full-size image preview with navigation between attachments.

use bytes::Bytes;
use opencode_api::generated::{ExperimentalMediaGetInput, MediaHash};
use opencode_ui::dialog::{DialogCx, FooterAction, FooterProps, layout};
use opencode_ui::prompt_input::attach::data_uri;
use opentui::native::ImageFit;
use opentui::widget::ImageView;

use crate::media::model::media_hash;
use crate::media::preview::Gallery;
use crate::prelude::*;

pub(crate) fn show_shared(tui: &Tui, images: Gallery, initial: usize) {
    show_gallery(tui, images, initial, None, None);
}

pub fn show(tui: &Tui, images: Vec<(String, Option<String>)>, initial: usize) {
    show_closing(tui, images, initial, None, None);
}

pub fn show_closing(
    tui: &Tui,
    images: Vec<(String, Option<String>)>,
    initial: usize,
    on_close: Option<Box<dyn FnOnce()>>,
    key: Option<String>,
) {
    show_gallery(tui, images.into(), initial, on_close, key);
}

fn show_gallery(tui: &Tui, images: Gallery, initial: usize, on_close: Option<Box<dyn FnOnce()>>, key: Option<String>) {
    if images.is_empty() {
        return;
    }
    let viewer = Rc::new(Viewer {
        tui: tui.weak(),
        index: Cell::new(initial.min(images.len() - 1)),
        images,
        root: View::new(&tui.app),
        cx: RefCell::new(Weak::new()),
        media: RefCell::default(),
        displayed: RefCell::default(),
    });
    let built = viewer.clone();
    tui.dialogs.replace(
        move |cx| {
            let viewer = built.clone();

            cx.dialogs.set_centered(true);
            *viewer.cx.borrow_mut() = Rc::downgrade(cx);
            let step = |direction: isize| {
                bind!(viewer, |viewer, _: Option<&str>, _: Option<&KeyEvent>| viewer.step(direction))
            };
            cx.layer(KeymapLayer::new(vec![
                TuiCommand::inline("left", step(-1)).title("Previous image").group("Dialog"),
                TuiCommand::inline("right", step(1)).title("Next image").group("Dialog"),
            ]));
            viewer.draw();
            let root = viewer.root.clone();
            // The dialog owns the viewer; its handlers hold weak references.
            cx.on_close(opentui::keymap::Disposer::new(move || drop(viewer)));
            root
        },
        on_close,
        DialogOptions::new(DialogSize::XLarge).key(key.unwrap_or_else(|| "prompt-image-viewer".to_owned())),
    );
}

struct Viewer {
    tui: Weak<Tui>,
    images: Gallery,
    index: Cell<usize>,
    root: View,
    cx: RefCell<Weak<DialogCx>>,
    /// In-flight reads and nearby results are local to this viewer.
    media: RefCell<HashMap<String, Load>>,
    /// One decoded view, also owned by the mounted body. Keep an index rather than cloning its URI.
    displayed: RefCell<Option<(usize, ImageView)>>,
}

impl Viewer {
    fn step(self: &Rc<Self>, direction: isize) {
        let count = self.images.len();
        if count < 2 {
            return;
        }
        let next = (self.index.get() as isize + direction).rem_euclid(count as isize);
        self.index.set(next as usize);
        let selected = self.images[self.index.get()].0.as_str();
        // Re-entering an image is a new attempt; a transient error must not poison the viewer.
        self.media.borrow_mut().retain(|uri, load| match load {
            Load::Pending => true,
            Load::Ready(_) => self.nearby(uri),
            Load::Failed => uri != selected && self.nearby(uri),
        });
        // A footer action runs inside the footer this replaces, so the redraw waits.
        if let Some(tui) = self.tui.upgrade() {
            tui.app.defer(bind!(self, |viewer, _| viewer.draw()));
        }
    }

    fn draw(self: &Rc<Self>) {
        let (Some(tui), Some(cx)) = (self.tui.upgrade(), self.cx.borrow().upgrade()) else { return };
        let app = &cx.app;
        let theme = &cx.theme;
        let index = self.index.get();
        let (uri, label) = &self.images[index];
        let height = app.size().1.saturating_sub(8).max(3);
        let displayed = self.displayed.take().filter(|(last, _)| self.images[*last].0 == *uri);
        // A theme rebuild or another slot showing this same image only needs layout again.
        let (image, failed) = if let Some((_, image)) = displayed {
            (Some(image.height(height)), false)
        } else {
            match self.bytes(&tui, uri) {
                Load::Pending => (None, false),
                Load::Failed => (None, true),
                Load::Ready(bytes) => {
                    let view = ImageView::new(app).fit(ImageFit::Contain).width(Length::Percent(100.0)).height(height);
                    match view.load(&bytes) {
                        Ok(view) => (Some(view), false),
                        Err(_) => (None, true),
                    }
                }
            }
        };
        let body = View::new(app).height(height);
        if let Some(image) = &image {
            body.add(image);
        }
        let name = if failed {
            "No preview".to_owned()
        } else {
            label.clone().unwrap_or_else(|| format!("Image {}", index + 1))
        };
        let footer_text = Text::new(app, name)
            .fg(if failed { theme.text.feedback.error.base } else { theme.text.muted })
            .wrap(WrapMode::None)
            .truncate(true);
        let mut primary = Vec::new();
        if self.images.len() > 1 {
            let action = |title: &str, key: &str, direction: isize| {
                FooterAction::new(title).key(key).on_trigger(bind!(self, |viewer| viewer.step(direction)))
            };
            primary = vec![action("previous", "←", -1), action("next", "→", 1)];
        }
        let head = header(
            &cx,
            HeaderProps { title: format!("Image {} of {}", index + 1, self.images.len()), ..HeaderProps::default() },
        );
        self.root.clear();
        self.root.add(&layout(
            &cx,
            &head,
            &body,
            Some(FooterProps { primary, children: vec![footer_text.as_any()], ..FooterProps::default() }),
        ));
        self.displayed.replace(image.map(|image| (index, image)));
        app.request_redraw();
    }

    /// Keep the selected image and its two navigation neighbors, including wraparound.
    fn nearby(&self, uri: &str) -> bool {
        let index = self.index.get();
        let count = self.images.len();
        let before = if index == 0 { count - 1 } else { index - 1 };
        [before, index, (index + 1) % count].into_iter().any(|at| self.images[at].0 == uri)
    }

    /// The image's bytes: a `data:` URI decodes in place, a `media:` ref shares pending and nearby results, and reloads after eviction.
    fn bytes(self: &Rc<Self>, tui: &Tui, uri: &str) -> Load {
        let Some(hash) = media_hash(uri) else {
            return data_uri(uri).map(Bytes::from).map_or(Load::Failed, Load::Ready);
        };
        if let Some(cached) = self.media.borrow().get(uri) {
            return cached.clone();
        }
        self.media.borrow_mut().insert(uri.to_owned(), Load::Pending);
        let client = tui.data.client().clone();
        let input = ExperimentalMediaGetInput { hash: MediaHash(hash.to_owned()) };
        let (weak, uri) = (Rc::downgrade(self), uri.to_owned());
        tui.app.spawn(
            async move { client.experimental_media_get(&input).await },
            bind!(weak, |viewer, _, result| {
                let selected = viewer.images[viewer.index.get()].0 == uri;
                let load = result.map_or(Load::Failed, Load::Ready);
                if !matches!(load, Load::Ready(_)) || viewer.nearby(&uri) {
                    viewer.media.borrow_mut().insert(uri, load);
                } else {
                    viewer.media.borrow_mut().remove(&uri);
                }
                if selected {
                    viewer.draw();
                }
            }),
        );
        Load::Pending
    }
}

#[derive(Clone)]
enum Load {
    Pending,
    Ready(Bytes),
    Failed,
}
