//! Show pending and answered questions in the transcript. The separate form collects answers.

use super::dispatch::{Inline, Props, ResultList};
use crate::prelude::*;
use crate::routes::session::messages::list::Context;

pub struct Question(ResultList<(String, String)>);

impl Question {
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
        let input = opencode_ui::tool_info::QuestionInput(props.input).questions().array();
        let questions = questions(input);
        let Some(answers) = props.metadata.get("answers").and_then(Value::as_array) else {
            let count = questions.count();
            self.0.summary(Inline {
                text: format!("Asked {count} question{}", if count == 1 { "" } else { "s" }),
                ..Inline::new(props, "→", "Asking questions…", count > 0)
            });
            return;
        };
        // Answer positions refer to the filtered questions. Ignore any unmatched trailing answers.
        let rows = |shown: Option<&[(String, String)]>| {
            if shown.is_some_and(|shown| {
                let mut previous = shown.iter();
                questions.clone().enumerate().all(|(i, question)| {
                    previous.next().is_some_and(|(old_question, old_answer)| {
                        question == old_question && answer_matches(answers.get(i), old_answer)
                    })
                }) && previous.next().is_none()
            }) {
                return None;
            }
            Some(questions.enumerate().map(|(i, q)| (q.to_owned(), answer(answers.get(i)))).collect())
        };
        self.0.show_with(cx, props, "# Questions", rows, |rows| {
            let list = View::new(cx.app).column().gap(1);
            for (question, answer) in rows {
                list.add(
                    &View::new(cx.app)
                        .column()
                        .child(&Text::new(cx.app, question.clone()).fg(cx.theme.text.muted))
                        .child(&Text::new(cx.app, answer.clone()).fg(cx.theme.text.base)),
                );
            }
            list
        });
    }
}

fn questions(items: &[Value]) -> impl Iterator<Item = &str> + Clone {
    items.iter().filter_map(|item| item.get("question")?.as_str()).filter(|question| !question.is_empty())
}

fn answer_parts(value: Option<&Value>) -> impl Iterator<Item = &str> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

fn answer_matches(value: Option<&Value>, displayed: &str) -> bool {
    let mut parts = answer_parts(value);
    let Some(first) = parts.next() else { return displayed == "(no answer)" };
    let Some(mut rest) = displayed.strip_prefix(first) else { return false };
    for part in parts {
        let Some(suffix) = rest.strip_prefix(", ").and_then(|rest| rest.strip_prefix(part)) else { return false };
        rest = suffix;
    }
    rest.is_empty()
}

fn answer(value: Option<&Value>) -> String {
    let mut parts = answer_parts(value);
    let Some(first) = parts.next() else { return "(no answer)".to_owned() };
    let mut text = first.to_owned();
    for part in parts {
        text.push_str(", ");
        text.push_str(part);
    }
    text
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{answer, questions};

    #[test]
    fn questions_and_answers_parse_as_ts_does() {
        let input = json!([{ "question": "Which?" }, { "question": "" }, { "header": "x" }, "y"]);
        assert_eq!(questions(input.as_array().unwrap()).collect::<Vec<_>>(), ["Which?"]);
        assert_eq!(answer(None), "(no answer)");
        assert_eq!(answer(Some(&json!({}))), "(no answer)");
        assert_eq!(answer(Some(&json!(["a", 1, "b"]))), "a, b");
        assert_eq!(answer(Some(&json!("c"))), "(no answer)");
        assert_eq!(answer(Some(&json!([]))), "(no answer)");
        assert_eq!(answer(Some(&json!(["", "b"]))), ", b");
        assert_eq!(answer(Some(&json!([""]))), "");
    }
}
