//! Release highlights dialog.

use opencode_ui::dialog::{DIALOG_INSET, FooterAction, FooterProps, layout};
use serde::Deserialize;

use crate::prelude::*;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Highlight {
    pub title: String,
    pub body: String,
}

pub fn show(tui: &Tui, version: &str, items: &[Highlight]) {
    let title = format!("What's new in {version}");
    let items = items.to_vec();
    tui.dialogs.replace(
        move |cx| {
            let overlay = cx.theme.page();
            cx.dialogs.set_centered(true);
            let app = &cx.app;
            let (_, height) = app.size();
            let max_height = (i32::from(height) * 6 / 10 - 2).max(6);

            let list = View::new(app).gap(1).padding_x(DIALOG_INSET).bg(overlay.background.raised.high);
            for item in &items {
                let body = Text::new(app, "").fg(overlay.text.muted).wrap(WrapMode::Word);
                body.set_text(
                    item.body
                        .split('`')
                        .enumerate()
                        .map(|(index, part)| {
                            let color = if index % 2 == 1 { overlay.text.base } else { overlay.text.muted };
                            Span::styled(part.to_owned(), Style::new().fg(color))
                        })
                        .collect::<Vec<_>>(),
                );
                list.add(
                    &View::new(app)
                        .child(&Text::new(app, item.title.clone()).fg(overlay.text.base).bold())
                        .child(&body),
                );
            }
            let scroll = cx.scroll_box().scrollbars(false).max_height(max_height);
            scroll.content_view().min_height(0);
            scroll.add(&list);
            cx.keep_scroll(&scroll);

            // The band owns the vertical padding so it stays visible while the highlights scroll.
            let band = View::new(app)
                .margin_edge(Edge::Left, -(DIALOG_INSET as i32))
                .margin_edge(Edge::Right, -(DIALOG_INSET as i32))
                .bg(overlay.background.raised.high)
                .padding_edge(Edge::Top, 1)
                .padding_edge(Edge::Bottom, 1)
                .child(&scroll);

            let dialogs = cx.dialogs.clone();
            let close = move || dialogs.clear();
            let [up, down, previous, next] =
                super::scroll_steps(&scroll, ["up", "down"], "Dialog", move || f64::from(max_height));
            let [home, end] = super::scroll_edges(&scroll, "Dialog");
            cx.layer(KeymapLayer::new(vec![
                TuiCommand::inline("return", {
                    let close = close.clone();
                    move |_, _| close()
                })
                .title("Close highlights")
                .group("Dialog"),
                up.clone().title("Scroll up"),
                up.bind(Bind::Key("k".into())).title("Scroll up"),
                down.clone().title("Scroll down"),
                down.bind(Bind::Key("j".into())).title("Scroll down"),
                previous.title("Previous page"),
                next.title("Next page"),
                home.title("Scroll to top"),
                end.title("Scroll to bottom"),
            ]));

            let mut ok = FooterAction::new("ok").key("enter");
            ok.on_trigger = Some(Rc::new(close));
            layout(
                cx,
                &header(cx, HeaderProps::new(title.clone())),
                &band,
                Some(FooterProps { primary: vec![ok], ..FooterProps::default() }),
            )
        },
        None,
        DialogOptions::default(),
    );
}
