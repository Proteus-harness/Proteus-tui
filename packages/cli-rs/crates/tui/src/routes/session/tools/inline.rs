use indexmap::IndexMap;
use serde_json::Value;

use super::dispatch::{Inline, Props, Status, finite, format_path, number};
use crate::routes::session::messages::list::Context;
use opencode_ui::tool_info::{Field, SearchInput, SkillInput, WebFetchInput, WebSearchInput, web_search_provider_name};

pub(super) fn read(cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let path = props.input.any_path().or_else(|| props.input.get("file_path").non_empty());
    let input = opencode_ui::tool_info::ReadInput(props.input);
    let proteus = props.part.name == "read_file";
    let label = if proteus { "read_file" } else { "Read" };
    let mut text = format!("{label} {}", format_path(cx, path));
    let start = props.input.get("start_line").value().or_else(|| input.offset().value());
    let observed = (proteus && props.status() == Status::Completed).then_some(props.metadata.as_ref());
    append_read_range(&mut text, start, input.limit(), observed);
    let icon = match props.status() {
        Status::Error => "✗",
        Status::Unknown => "·",
        _ if proteus => "✓",
        _ => "→",
    };

    Inline {
        spinner: props.status() == Status::Running && path.is_some(),
        text,
        ..Inline::new_preview(props, icon, if proteus { "Чтение файла…" } else { "Reading file…" }, path.is_some())
    }
}

fn append_read_range(
    text: &mut String,
    start: Option<&Value>,
    limit: Field<'_>,
    observed: Option<&IndexMap<String, Value>>,
) {
    if start.is_none() && limit.value().is_none() {
        return;
    }
    if let Some(observed) = observed
        && let Some(first) = observed.get("start_line").and_then(Value::as_u64).filter(|line| *line > 0)
    {
        if let Some(last) = observed.get("end_line").and_then(Value::as_u64).filter(|line| *line >= first) {
            text.push_str(&format!(":{first}-{last}"));
            return;
        }
        if observed.get("end_line").is_some_and(Value::is_null)
            && observed.get("returned_lines").and_then(Value::as_u64) == Some(0)
            && observed.get("truncated").and_then(Value::as_bool) == Some(false)
        {
            text.push_str(&format!(" (нет строк с {first})"));
            return;
        }
    }
    let offset = finite(start).unwrap_or(1.0);
    text.push_str(&format!(":{}-", number(offset)));
    if limit.truthy() {
        let limit = finite(limit.value()).unwrap_or(0.0);
        text.push_str(&number(offset + limit - 1.0));
    }
}

pub(super) fn glob(cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let count = finite(props.metadata.get("count"));
    search(cx, props, "Glob", "Finding files…", count)
}

/// The line Glob and Grep share: `Glob "<pattern>" in <path> (<n> matches)`.
fn search(cx: &Context<'_>, props: &Props<'_>, name: &str, pending: &str, matches: Option<f64>) -> Inline {
    let pattern = SearchInput(props.input).pattern().str();
    let mut text = format!("{name} \"{}\" ", pattern.unwrap_or_default());
    if let Some(path) = props.input.path().non_empty() {
        text.push_str(&format!("in {} ", format_path(cx, Some(path))));
    }
    if let Some(matches) = matches {
        let noun = if matches == 1.0 { "match" } else { "matches" };
        text.push_str(&format!("({} {noun})", number(matches)));
    }
    Inline { text, ..Inline::new_preview(props, "✱", pending, pattern.is_some_and(|pattern| !pattern.is_empty())) }
}

pub(super) fn grep(cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let matches = finite(props.metadata.get("matches"));
    search(cx, props, "Grep", "Searching content…", matches)
}

fn proteus_web(props: &Props<'_>, field: &str) -> Inline {
    let name = &props.part.name;
    let icon = if props.error().is_some() { "✗" } else { "✓" };
    Inline { text: format!("{name} {field}"), ..Inline::new_preview(props, icon, name, !field.is_empty()) }
}

pub(super) fn webfetch(_cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let url = WebFetchInput(props.input).url().text();
    if props.part.name == "web_fetch" {
        return proteus_web(props, url);
    }
    Inline { text: format!("WebFetch {url}"), ..Inline::new_preview(props, "%", "Fetching from the web…", !url.is_empty()) }
}

pub(super) fn websearch(_cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let query = WebSearchInput(props.input).query().text();
    if props.part.name == "web_search" {
        return proteus_web(props, query);
    }
    // `<Show when={stringValue(metadata.provider)}>`: an empty name is no provider.
    let provider = props.metadata.get("provider").filter(|value| value.as_str().is_some_and(|value| !value.is_empty()));
    let label = match provider {
        Some(provider) => format!("Web Search via {}", web_search_provider_name(provider)),
        None => "Web Search".to_owned(),
    };
    Inline { text: format!("{label} \"{query}\""), ..Inline::new_preview(props, "◈", "Searching web…", !query.is_empty()) }
}

pub(super) fn skill(_cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let name = props.metadata.get("name").and_then(serde_json::Value::as_str).or(SkillInput(props.input).id().str());
    Inline {
        text: format!("Skill \"{}\"", name.unwrap_or_default()),
        ..Inline::new_preview(props, "→", "Loading skill…", name.is_some_and(|name| !name.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencode_ui::tool_info::ToolInput;
    use serde_json::json;

    fn label(input: Value, observed: Option<IndexMap<String, Value>>) -> String {
        let mut text = "file.txt".to_owned();
        let input = ToolInput::json(&input);
        append_read_range(&mut text, input.get("start_line").value(), input.get("limit"), observed.as_ref());
        text
    }

    #[test]
    fn completed_range_uses_returned_lines_instead_of_the_requested_limit() {
        let observed = IndexMap::from([
            ("start_line".into(), json!(2)),
            ("end_line".into(), json!(3)),
            ("returned_lines".into(), json!(2)),
        ]);
        assert_eq!(label(json!({"start_line":2,"limit":100}), Some(observed)), "file.txt:2-3");
    }

    #[test]
    fn completed_range_can_report_no_lines_beyond_eof() {
        let observed = IndexMap::from([
            ("start_line".into(), json!(18)),
            ("end_line".into(), Value::Null),
            ("returned_lines".into(), json!(0)),
            ("truncated".into(), json!(false)),
        ]);
        assert_eq!(label(json!({"start_line":18}), Some(observed.clone())), "file.txt (нет строк с 18)");
        let mut capped = observed;
        capped.insert("truncated".into(), json!(true));
        assert_eq!(label(json!({"start_line":18}), Some(capped)), "file.txt:18-");
    }

    #[test]
    fn requested_range_is_used_for_old_pending_or_unusable_metadata() {
        assert_eq!(label(json!({"start_line":2,"limit":4}), None), "file.txt:2-5");
        let broken = IndexMap::from([("start_line".into(), json!(2)), ("end_line".into(), json!(1))]);
        assert_eq!(label(json!({"start_line":2,"limit":4}), Some(broken)), "file.txt:2-5");
        assert_eq!(label(json!({"start_line":2}), None), "file.txt:2-");
        assert_eq!(label(json!({}), None), "file.txt");
    }
}
