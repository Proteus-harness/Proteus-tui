//! Plain thumbnails for draft attachments and transcript rows. Each caller owns its loading and click behavior.
use opentui::native::ImageFit;
use opentui::widget::ImageView;

use crate::prelude::*;

pub(crate) const VISIBLE: usize = 3;
/// All cells share one copy, including off-screen attachments and captions for the viewer.
pub(crate) type Gallery = Rc<[(String, Option<String>)]>;

pub(crate) fn height(app: &App) -> u16 {
    (app.size().1 / 4).clamp(4, 8)
}

/// Populate the visible cells. The overflow label is interactive only in the draft.
pub(crate) fn row(
    app: &App,
    root: &View,
    images: &[(String, Option<String>)],
    height: u16,
    fill: impl Fn(&View, &str, usize),
) -> Option<(View, Text)> {
    let cell = |width: u16| {
        View::new(app).width(width).height(height).shrink(1.0).align_items(Align::Center).justify(Justify::Center)
    };
    for (index, (uri, _)) in images.iter().take(VISIBLE).enumerate() {
        let cell = cell(height * 2).basis(Length::Cells(f32::from(height * 2)));
        fill(&cell, uri, index);
        root.add(&cell);
    }
    (images.len() > VISIBLE).then(|| {
        let label = Text::new(app, format!("+{} more", images.len() - VISIBLE)).wrap(WrapMode::None);
        (cell(8), label)
    })
}

/// Add a thumbnail or return the installed fallback text to the caller for restyling.
pub(crate) fn place(app: &App, cell: &View, bytes: Option<&[u8]>) -> Option<Text> {
    let image = ImageView::new(app).fit(ImageFit::Cover).width(Length::Percent(100.0)).height(Length::Percent(100.0));
    if let Some(Ok(image)) = bytes.map(|bytes| image.load(bytes)) {
        cell.add(&image);
        None
    } else {
        let text = Text::new(app, "No preview");
        cell.add(&text);
        Some(text)
    }
}
