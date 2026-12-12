//! File-read status and loaded paths.

use super::dispatch::{Inline, Props, Status, finite, format_path, number};
use super::generic::Disclosure;
use crate::prelude::*;
use crate::routes::session::messages::list::Context;

pub struct Read {
    root: View,
    inline: Disclosure,
    loaded: View,
    shown: RefCell<Option<Vec<String>>>,
}

impl Read {
    pub fn new(cx: &Context<'_>) -> Self {
        let inline = Disclosure::new(cx);
        let loaded = View::new(cx.app).column();
        let root = View::new(cx.app).column().shrink(0.0).child(inline.root()).child(&loaded);
        Self { root, inline, loaded, shown: RefCell::default() }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, _cx: &Context<'_>) {
        self.inline.restyle();
        self.shown.take();
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let path = props.input.any_path().or_else(|| props.input.get("file_path").non_empty());
        let input = opencode_ui::tool_info::ReadInput(props.input);
        let proteus = props.part.name == "read_file";
        let label = if proteus { "read_file" } else { "Read" };
        let mut text = format!("{label} {}", format_path(cx, path));
        let start = props.input.get("start_line").value().or_else(|| input.offset().value());
        if start.is_some() || input.limit().value().is_some() {
            let offset = finite(start).unwrap_or(1.0);
            text.push_str(&format!(":{}-", number(offset)));
            if input.limit().truthy() {
                let limit = finite(input.limit().value()).unwrap_or(0.0);
                text.push_str(&number(offset + limit - 1.0));
            }
        }
        let icon = match props.status() {
            Status::Error => "✗",
            Status::Unknown => "·",
            _ if proteus => "✓",
            _ => "→",
        };
        self.inline.set(
            cx,
            props,
            Inline {
                spinner: props.status() == Status::Running && path.is_some(),
                text,
                ..Inline::new(
                    props,
                    icon,
                    if proteus { "Чтение файла…" } else { "Reading file…" },
                    path.is_some() || !matches!(props.status(), Status::Running | Status::Streaming),
                )
            },
        );

        let loaded: Vec<String> = match props.metadata.get("loaded") {
            Some(Value::Array(items)) if props.status() == Status::Completed => {
                items.iter().filter_map(Value::as_str).map(|path| format_path(cx, Some(path))).collect()
            }
            _ => Vec::new(),
        };
        if self.shown.borrow().as_ref() == Some(&loaded) {
            return;
        }
        self.loaded.clear();
        for path in &loaded {
            self.loaded.add(
                &View::new(cx.app)
                    .padding_edge(Edge::Left, 6)
                    .child(&Text::new(cx.app, format!("↳ Loaded {path}")).fg(cx.theme.text.muted)),
            );
        }
        *self.shown.borrow_mut() = Some(loaded);
    }
}
