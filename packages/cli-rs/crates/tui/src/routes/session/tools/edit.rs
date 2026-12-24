//! Display the edit diff when a patch is available.

use opentui::widget::DiffView;

use super::diagnostics;
use super::dispatch::{Block, BlockTool, Header, Props, Status, content_width, fingerprint, format_path};
use super::patch::{Changes, diff_layout};
use crate::prelude::*;
use crate::routes::session::messages::list::Context;

pub struct Edit {
    block: BlockTool,
    shown: RefCell<Option<Shown>>,
    paints: Paints,
}

struct Shown {
    patch: u64,
    path: String,
    view: DiffView,
    wrap: WrapMode,
    diagnostics: Vec<diagnostics::Diagnostic>,
    input_path: String,
}

impl Edit {
    pub fn new(cx: &Context<'_>) -> Self {
        Self { block: BlockTool::new(cx), shown: RefCell::default(), paints: Paints::default() }
    }

    pub fn root(&self) -> &View {
        self.block.root()
    }

    pub fn restyle(&self, cx: &Context<'_>) {
        self.block.restyle();
        self.paints.restyle(cx.theme);
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let input_path = props.input.path().str();
        // `parseApplyPatchFiles(...)[0]`: the first complete file.
        let file = Changes::Patch.files(props.metadata.get("files")).next();
        let path = file.as_ref().map(|file| file.relative_path).or(input_path);
        let header = if file.is_some() || input_path.is_some_and(|path| !path.is_empty()) {
            Header::Path { label: "← Edit".to_owned(), value: format_path(cx, path) }
        } else {
            Header::Title("# Preparing edit…".to_owned())
        };
        self.block.set(Block {
            header,
            spinner: file.is_none() && props.status() == Status::Streaming,
            permission: props.permission,
            error: props.error().map(str::to_owned),
            clickable: false,
            width: content_width(cx),
        });

        let Some(file) = file else {
            self.block.show_children(false);
            if self.shown.take().is_some() {
                self.block.children().clear();
                self.paints.clear();
            }
            return;
        };
        let (view, wrap) = diff_layout(cx, content_width(cx));
        let input_path = input_path.unwrap_or_default();
        let errors = diagnostics::Visible::read(props.metadata.get("diagnostics"), input_path);
        let patch = fingerprint(&file.patch);
        if self.shown.borrow().as_ref().is_some_and(|shown| {
            shown.patch == patch
                && shown.path == file.relative_path
                && shown.view == view
                && shown.wrap == wrap
                && shown.input_path == input_path
                && errors.matches_owned(&shown.diagnostics)
        }) {
            return;
        }
        let shown = Shown {
            patch,
            path: file.relative_path.to_owned(),
            view,
            wrap,
            diagnostics: errors.owned(),
            input_path: input_path.to_owned(),
        };
        let children = self.block.children();
        children.clear();
        self.paints.clear();
        let diff = opencode_ui::diff::view_painted(
            cx.app,
            cx.theme,
            cx.syntax,
            file.patch,
            shown.view,
            opentui::syntax::filetype_for_path(&shown.path),
            shown.wrap,
            0,
            &self.paints,
        );
        children.add(&View::new(cx.app).padding_edge(Edge::Left, 1).padding_edge(Edge::Right, 1).child(&diff));
        if let Some(errors) = errors.view(cx, &self.paints) {
            children.add(&errors);
        }
        self.block.show_children(true);
        *self.shown.borrow_mut() = Some(shown);
    }
}
