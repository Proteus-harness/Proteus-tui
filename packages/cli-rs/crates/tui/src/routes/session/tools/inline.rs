use super::dispatch::{Inline, Props, Status, finite, format_path, number};
use crate::routes::session::messages::list::Context;
use opencode_ui::tool_info::{SearchInput, SkillInput, WebFetchInput, WebSearchInput, web_search_provider_name};

pub(super) fn read(cx: &Context<'_>, props: &Props<'_>) -> Inline {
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

    Inline {
        spinner: props.status() == Status::Running && path.is_some(),
        text,
        ..Inline::new(props, icon, if proteus { "Чтение файла…" } else { "Reading file…" }, path.is_some())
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
    Inline { text, ..Inline::new(props, "✱", pending, pattern.is_some_and(|pattern| !pattern.is_empty())) }
}

pub(super) fn grep(cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let matches = finite(props.metadata.get("matches"));
    search(cx, props, "Grep", "Searching content…", matches)
}

fn proteus_web(props: &Props<'_>, field: &str) -> Inline {
    let name = &props.part.name;
    let icon = if props.error().is_some() { "✗" } else { "✓" };
    Inline { text: format!("{name} {field}"), ..Inline::new(props, icon, name, !field.is_empty()) }
}

pub(super) fn webfetch(_cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let url = WebFetchInput(props.input).url().text();
    if props.part.name == "web_fetch" {
        return proteus_web(props, url);
    }
    Inline { text: format!("WebFetch {url}"), ..Inline::new(props, "%", "Fetching from the web…", !url.is_empty()) }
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
    Inline { text: format!("{label} \"{query}\""), ..Inline::new(props, "◈", "Searching web…", !query.is_empty()) }
}

pub(super) fn skill(_cx: &Context<'_>, props: &Props<'_>) -> Inline {
    let name = props.metadata.get("name").and_then(serde_json::Value::as_str).or(SkillInput(props.input).id().str());
    Inline {
        text: format!("Skill \"{}\"", name.unwrap_or_default()),
        ..Inline::new(props, "→", "Loading skill…", name.is_some_and(|name| !name.is_empty()))
    }
}
