//! File-read status and loaded paths.

use super::dispatch::{Props, Status, path_formatter};
use super::generic::Generic;
use crate::prelude::*;
use crate::routes::session::messages::list::Context;
use opencode_ui::tool_info::ToolKind;

pub struct Read {
    root: View,
    inline: Generic,
    loaded: View,
    shown: RefCell<Option<Vec<String>>>,
}

impl Read {
    pub fn new(cx: &Context<'_>) -> Self {
        let inline = Generic::for_kind(cx, ToolKind::Read);
        let loaded = View::new(cx.app).column();
        let root = View::new(cx.app).column().shrink(0.0).child(inline.root()).child(&loaded);
        Self { root, inline, loaded, shown: RefCell::default() }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        self.inline.restyle(cx);
        self.shown.take();
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        self.inline.update(cx, props);

        let loaded: Vec<String> = match props.metadata.get("loaded") {
            Some(Value::Array(items)) if props.status() == Status::Completed => {
                let mut paths = items.iter().filter_map(Value::as_str).peekable();
                if paths.peek().is_some() {
                    paths.map(path_formatter(cx.directory)).collect()
                } else {
                    Vec::new()
                }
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
