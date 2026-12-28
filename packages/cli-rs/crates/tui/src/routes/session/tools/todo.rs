//! Todo tool summary and checklist.

use opencode_ui::tool_info::{Todo as Item, TodoInput, TodoStatus, parse_todos, todo_marker, todo_rows};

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
        let value = (status == Status::Completed)
            .then(|| TodoInput(props.input).todos().value())
            .flatten()
            .unwrap_or(&Value::Null);
        let paint = |todos: &[Item]| {
            let list = View::new(cx.app).column();
            for todo in todos {
                list.add(&item(cx.app, cx.theme, todo));
            }
            list
        };
        if value.as_array().is_some_and(|items| items.len() >= 4) {
            let mut rows = todo_rows(value).peekable();
            if rows.peek().is_some() {
                self.0.show_with(cx, props, "# Todos", |shown| refresh_rows(rows, shown), paint);
                return;
            }
        } else {
            let todos = parse_todos(value);
            if !todos.is_empty() {
                self.0.show(cx, props, "# Todos", todos, paint);
                return;
            }
        }
        self.0.summary(Inline {
            text: if status == Status::Error { "Todo update failed" } else { "Cleared todos" }.to_owned(),
            ..Inline::new(props, "⚙", "Updating todos…", matches!(status, Status::Completed | Status::Error))
        });
    }
}

/// Keep the list on a sibling update without owning its strings again. On a real change,
/// reuse the equal prefix as the source of those rows instead of walking the input twice.
fn refresh_rows<'a>(
    mut rows: impl Iterator<Item = (&'a str, TodoStatus)>,
    shown: Option<&[Item]>,
) -> Option<Vec<Item>> {
    let own = |(content, status): (&str, _)| Item { content: content.to_owned(), status };
    let Some(shown) = shown else { return Some(rows.map(own).collect()) };
    let mismatch = shown.iter().enumerate().find_map(|(index, old)| {
        let next = rows.next();
        (!next.is_some_and(|(content, status)| content == old.content && status == old.status)).then_some((index, next))
    });
    let (prefix, first_new) = match mismatch {
        Some(mismatch) => mismatch,
        None => (shown.len(), Some(rows.next()?)),
    };
    let mut next = Vec::new();
    // Grow just as the original filtered collection would, including sparse lists.
    for item in &shown[..prefix] {
        next.push(item.clone());
    }
    for item in first_new.into_iter().chain(rows).map(own) {
        next.push(item);
    }
    Some(next)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_same_filtered_checklist_reuses_rows() {
        let cases = [
            Value::Null,
            json!([false, {"content":""}, {"content":1}]),
            json!([{"content":"a"}]),
            json!([6, {"content":"a","status":"unrecognized"}]),
            json!([{"content":"a","status":"in_progress"}, {"content":"文","status":"cancelled"}]),
            json!([{"content":"a","status":"in_progress"}, {"content":"文","status":"completed"}]),
            json!([{"content":"a","status":"in_progress"}, {"content":"文","status":"cancelled"}, {"content":"c"}]),
            json!([{"content":"文","status":"cancelled"}, {"content":"a","status":"in_progress"}]),
        ];
        for prior in &cases {
            let shown = parse_todos(prior);
            for input in &cases {
                let next = parse_todos(input);
                assert_eq!(refresh_rows(todo_rows(input), Some(&shown)), (shown != next).then_some(next.clone()));
                assert_eq!(refresh_rows(todo_rows(input), None), Some(next));
            }
        }
    }
}
