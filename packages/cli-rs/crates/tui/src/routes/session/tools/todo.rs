//! Todo tool summary and checklist.

use opencode_ui::tool_info::{Todo as Item, TodoInput, TodoStatus, todo_marker};

use super::dispatch::{Inline, Props, ResultList, Status};
use crate::prelude::*;
use crate::routes::session::messages::list::Context;

pub struct Todo(ResultList<Item>);

impl Todo {
    pub fn new(cx: &Context<'_>) -> Self {
        Self(ResultList::new(cx))
    }

    pub fn root(&self) -> &View {
        &self.0.root
    }

    pub fn restyle(&self, _cx: &Context<'_>) {
        self.0.restyle();
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let status = props.status();
        let todos = (status == Status::Completed).then(|| TodoInput(props.input).items());
        let Some(todos) = todos.filter(|todos| !todos.is_empty()) else {
            self.0.summary(Inline {
                text: if status == Status::Error { "Todo update failed" } else { "Cleared todos" }.to_owned(),
                ..Inline::new(props, "⚙", "Updating todos…", matches!(status, Status::Completed | Status::Error))
            });
            return;
        };
        self.0.show(cx, props, "# Todos", todos, |todos| {
            let list = View::new(cx.app).column();
            for todo in todos {
                list.add(&item(cx.app, cx.theme, todo));
            }
            list
        });
    }
}

pub fn item(app: &App, theme: &Theme, todo: &Item) -> View {
    let fg = match todo.status {
        TodoStatus::InProgress => theme.text.feedback.warning.base,
        TodoStatus::Cancelled => theme.text.faint,
        _ => theme.text.muted,
    };
    let text = Text::new(app, todo.content.clone()).grow(1.0).wrap(WrapMode::Word).fg(fg);
    if todo.status == TodoStatus::Cancelled {
        text.strikethrough();
    }
    View::new(app)
        .row()
        .child(&Text::new(app, format!("{} ", todo_marker(todo.status, false))).shrink(0.0).fg(fg))
        .child(&text)
}
